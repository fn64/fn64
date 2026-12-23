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
//! aot-cache/<rom sha256>/failed.json              why this engine cannot build it
//! aot-cache/<rom sha256>/scratch/<revision>/      an unfinished build's shards
//! ```
//!
//! What to build and when is decided by [`crate::aot_policy`]; this module
//! builds, publishes and cleans up. A game keeps one build: the next engine's
//! replaces it once published. Nothing outside `aot-cache` is ever deleted.
//!
//! The executable contains code derived from the user's own ROM: these
//! directories are private and nothing here may be distributed.

use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::aot_guard::{self, Guarded, Leash};
use crate::aot_policy::{
    self, BesideGame, Build, Job, Pace, Play, Reason, Rules, Source, Standing, Step,
};
use crate::cli::NativeKnobs;
use crate::profile_paths::ProfilePaths;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// How soon builds notice a game another process started or ended.
const PLAY_POLL: Duration = Duration::from_millis(250);
const RECEIPT_SCHEMA: &str = "fn64.native-game.v1";
const BUILDER: &str = "fn64-discover";
const HOST_RECORDS: &str = "shell.jsonl";
const ENGINE_MANIFEST: &str = "engine.json";
const FAILURE_SCHEMA: &str = "fn64.native-game-failure.v1";
const STAGING_PREFIX: &str = ".build-";
/// The builder's folder of finished shards inside its `TMPDIR`. A shard is
/// renamed into it whole and checked on every use, so it survives a kill.
const SHARD_CACHE: &str = "fn64-rom-recompile-rlib-cache-v1";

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

#[derive(Serialize, Deserialize)]
struct FailureRecord {
    schema: String,
    engine_revision: String,
    reason: String,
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

    fn failure(&self, sha: &str) -> PathBuf {
        self.dir(sha).join("failed.json")
    }

    /// Unfinished work on `sha`, one folder per engine revision.
    fn scratch(&self, sha: &str) -> PathBuf {
        self.dir(sha).join("scratch")
    }

    /// Held while building `sha`, or cleaning up after it, by any process.
    fn build_lock(&self, sha: &str) -> std::io::Result<File> {
        File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir(sha).join("build.lock"))
    }

    fn read_receipt(&self, sha: &str) -> Option<Receipt> {
        serde_json::from_slice(&std::fs::read(self.receipt(sha)).ok()?).ok()
    }

    fn standing(&self, sha: &str) -> Standing {
        if self.lookup(sha).is_some() {
            return Standing::Current;
        }
        let failure = std::fs::read(self.failure(sha))
            .ok()
            .and_then(|text| serde_json::from_slice::<FailureRecord>(&text).ok())
            .filter(|failure| {
                failure.schema == FAILURE_SCHEMA && failure.engine_revision == self.revision
            });
        match failure {
            Some(failure) => Standing::Failed(failure.reason),
            None if self.read_receipt(sha).is_some() => Standing::Stale,
            None => Standing::Missing,
        }
    }

    fn record_failure(&self, sha: &str, reason: &str) -> std::io::Result<()> {
        let record = FailureRecord {
            schema: FAILURE_SCHEMA.to_owned(),
            engine_revision: self.revision.clone(),
            reason: reason.to_owned(),
        };
        std::fs::write(self.failure(sha), serde_json::to_vec_pretty(&record)?)
    }

    /// The builder's `TMPDIR` for `sha`, holding only shards this engine
    /// finished in an interrupted build. Needs the build lock.
    fn prepare_scratch(&self, sha: &str) -> std::io::Result<PathBuf> {
        let all = self.scratch(sha);
        let current = all.join(&self.revision);
        private_dir(&current)?;
        remove_children(&all, |name| name != self.revision.as_str())?;
        remove_children(&current, |name| name != SHARD_CACHE)?;
        let shards = current.join(SHARD_CACHE);
        if shards.is_dir() {
            // Only half-written shards are in folders.
            remove_children(&shards, |_| true)?;
        }
        Ok(current)
    }

    /// Remove what builds killed with their process left behind, except the
    /// shards their successors can use.
    fn sweep(&self) -> std::io::Result<()> {
        let games = match std::fs::read_dir(&self.root) {
            Ok(games) => games,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        // Older versions shared one scratch folder between all games.
        remove_children(&self.root, |name| name == "scratch")?;
        for game in games {
            let game = game?;
            let name = game.file_name();
            let Some(sha) = name.to_str().filter(|name| is_sha256(name)) else {
                continue;
            };
            // `file_type` does not follow a link out of the cache.
            if !game.file_type()?.is_dir() {
                continue;
            }
            match self.build_lock(sha)?.try_lock() {
                // Unlocked again when the file closes at the end of this arm.
                Ok(()) => remove_stagings(&game.path())?,
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        Ok(())
    }

    /// The native game for `sha`, if this engine built it and it is intact.
    fn lookup(&self, sha: &str) -> Option<PathBuf> {
        let receipt = self.read_receipt(sha)?;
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
        std::fs::rename(staged, self.receipt(sha))?;
        match std::fs::remove_file(self.failure(sha)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("[fn64-shell] cannot forget an earlier failed build: {error}");
            }
            _ => {}
        }
        Ok(())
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

fn is_sha256(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn remove_stagings(game: &Path) -> std::io::Result<()> {
    remove_children(game, |name| {
        name.to_str()
            .is_some_and(|name| name.starts_with(STAGING_PREFIX))
    })
}

/// Remove the folders in `folder` whose name `unwanted` accepts. Links and
/// files stay.
fn remove_children(
    folder: &Path,
    unwanted: impl Fn(&std::ffi::OsStr) -> bool,
) -> std::io::Result<()> {
    for child in std::fs::read_dir(folder)? {
        let child = child?;
        if child.file_type()?.is_dir() && unwanted(&child.file_name()) {
            std::fs::remove_dir_all(child.path())?;
        }
    }
    Ok(())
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
    /// Stopped where it was until a game ends or a request is done.
    Paused,
    Ready,
    Failed(String),
}

impl Phase {
    pub fn to_ui(&self) -> fn64_ui::couch::NativeStatus<'_> {
        use fn64_ui::couch::NativeStatus;
        match self {
            Self::InstantReady => NativeStatus::InstantReady,
            Self::Queued => NativeStatus::Queued,
            Self::Discovering => NativeStatus::Discovering,
            Self::Compiling => NativeStatus::Compiling,
            Self::Paused => NativeStatus::Paused,
            Self::Ready => NativeStatus::Ready,
            Self::Failed(reason) => NativeStatus::Failed { reason },
        }
    }
}

impl From<&Standing> for Phase {
    fn from(standing: &Standing) -> Self {
        match standing {
            Standing::Missing | Standing::Stale => Self::InstantReady,
            Standing::Current => Self::Ready,
            Standing::Failed(reason) => Self::Failed(reason.clone()),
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

    fn command(&self, rom: &Path, out: &Path, scratch: &Path, jobs: usize, pace: Pace) -> Command {
        // Both apply to everything the builder starts.
        let (launcher, yielding): (_, &[&str]) = match pace {
            Pace::Full => ("/usr/bin/nice", &["-n", "10"]),
            // Efficiency cores and throttled disk access.
            Pace::Background if cfg!(target_os = "macos") => ("/usr/sbin/taskpolicy", &["-b"]),
            Pace::Background => ("/usr/bin/nice", &["-n", "19"]),
        };
        let mut command = Command::new(launcher);
        command.args(yielding).arg(self.dir.join(BUILDER));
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

/// A game on the player's shelf, most recently played first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shelved {
    pub path: PathBuf,
    pub source: Source,
}

struct Running {
    build: Build<PathBuf>,
    /// The builder's processes, while there are any.
    leash: Option<Leash>,
    /// Being killed; its thread has yet to notice.
    cancelled: bool,
}

#[derive(Default)]
struct State {
    phases: HashMap<PathBuf, Phase>,
    standings: HashMap<PathBuf, Standing>,
    shelf: Vec<Shelved>,
    waiting: Vec<Job<PathBuf>>,
    running: Vec<Running>,
    /// Requests so far, which orders them.
    requests: u64,
    automatic: bool,
    /// What this process plays, or runs as a child.
    play: Play,
    watching: bool,
    swept: bool,
    closing: bool,
}

impl State {
    /// The build of `rom` that is not being cancelled.
    fn live(&mut self, rom: &Path) -> Option<&mut Running> {
        self.running
            .iter_mut()
            .find(|running| !running.cancelled && running.build.job.key == rom)
    }

    fn idle(&self) -> bool {
        self.waiting.is_empty() && self.running.is_empty()
    }
}

/// Why a build ended without a native game.
#[derive(Debug)]
enum Stop {
    /// Cancelled or shut down: unfinished, not failed.
    Interrupted,
    Failed(String),
}

impl From<String> for Stop {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    notify: Box<dyn Fn() + Send + Sync>,
    cache: Cache,
    engine: Result<Engine, String>,
    /// See [`crate::play_lease`].
    lease: PathBuf,
    beside_game: BesideGame,
    worker_limit: usize,
    jobs_per_worker: usize,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("a native build worker panicked")
    }

    fn rules(&self, state: &State) -> Rules {
        Rules {
            automatic: state.automatic,
            beside_game: self.beside_game,
            workers: self.worker_limit,
        }
    }

    /// Queue the automatic builds the shelf calls for.
    fn replan(&self, state: &mut State) {
        // A process that cannot run them leaves the player's button alone.
        if !aot_policy::automatic_may_run(self.rules(state), state.play) {
            return;
        }
        for (order, game) in std::mem::take(&mut state.shelf).into_iter().enumerate() {
            let order = order as u64;
            let queued = state.waiting.iter_mut().find(|job| job.key == game.path);
            if let Some(job) = queued {
                if job.reason.is_automatic() {
                    job.order = order;
                }
            } else if state.phases.get(&game.path) == Some(&Phase::InstantReady) {
                let reason = state
                    .standings
                    .get(&game.path)
                    .and_then(|standing| aot_policy::reason_to_build(game.source, standing));
                if let Some(reason) = reason {
                    state.phases.insert(game.path.clone(), Phase::Queued);
                    state.waiting.push(Job {
                        key: game.path.clone(),
                        reason,
                        order,
                    });
                }
            }
            state.shelf.push(game);
        }
    }

    /// Carry out what the policy says now. Returns whether anything changed.
    fn drive(self: &Arc<Self>, state: &mut State) -> bool {
        if state.closing || state.idle() {
            return false;
        }
        let play = self.play(state);
        let live: Vec<Build<PathBuf>> = state
            .running
            .iter()
            .filter(|running| !running.cancelled)
            .map(|running| running.build.clone())
            .collect();
        // One build per ROM file: its cancelled one has to be gone first.
        let ready: Vec<Job<PathBuf>> = state
            .waiting
            .iter()
            .filter(|job| state.running.iter().all(|run| run.build.job.key != job.key))
            .cloned()
            .collect();
        let steps = aot_policy::decide(self.rules(state), play, &ready, &live);
        let changed = !steps.is_empty();
        for step in steps {
            match step {
                Step::Start(rom, pace) => self.start(state, &rom, pace),
                Step::Pause(rom) => {
                    let running = state.live(&rom).expect("paused builds are live");
                    running.build.paused = true;
                    if let Some(leash) = &running.leash {
                        leash.stop();
                    }
                }
                Step::Resume(rom) => {
                    let running = state.live(&rom).expect("resumed builds are live");
                    running.build.paused = false;
                    if let Some(leash) = &running.leash {
                        leash.resume();
                    }
                }
                Step::Cancel(rom) => {
                    state.waiting.retain(|job| job.key != rom);
                    if let Some(running) = state.live(&rom) {
                        running.cancelled = true;
                        if let Some(leash) = &mut running.leash {
                            leash.kill();
                        }
                    }
                    state.phases.insert(rom, Phase::InstantReady);
                }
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

    fn play(&self, state: &State) -> Play {
        if state.play != Play::Nothing {
            return state.play;
        }
        match crate::play_lease::is_held(&self.lease) {
            Ok(true) => Play::Solo,
            Ok(false) => Play::Nothing,
            Err(error) => {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    eprintln!(
                        "[fn64-shell] native builds cannot tell whether a game is running: {error}"
                    );
                });
                Play::Nothing
            }
        }
    }

    fn start(self: &Arc<Self>, state: &mut State, rom: &Path, pace: Pace) {
        let waiting = state.waiting.iter().position(|job| job.key == rom);
        let job = state.waiting.remove(waiting.expect("started builds wait"));
        state.running.push(Running {
            build: Build {
                job,
                pace,
                paused: false,
            },
            leash: None,
            cancelled: false,
        });
        let shared = Arc::clone(self);
        let path = rom.to_path_buf();
        if let Err(error) = spawn("fn64-aot-build", move || shared.run(&path, pace)) {
            state.running.pop();
            let phase = Phase::Failed(format!("cannot start a build: {error}"));
            state.phases.insert(rom.to_path_buf(), phase);
        }
    }

    /// Follow games other processes start and end, while there is work.
    fn watch(self: Arc<Self>) {
        let mut state = self.state();
        while !state.closing && !state.idle() {
            state = self
                .changed
                .wait_timeout(state, PLAY_POLL)
                .expect("a native build worker panicked")
                .0;
            let changed = self.drive(&mut state);
            for running in &state.running {
                if let (true, false, Some(leash)) =
                    (running.build.paused, running.cancelled, &running.leash)
                {
                    leash.stop();
                }
            }
            if changed {
                drop(state);
                (self.notify)();
                state = self.state();
            }
        }
        state.watching = false;
    }

    fn run(self: &Arc<Self>, rom: &Path, pace: Pace) {
        if pace == Pace::Background {
            aot_guard::run_thread_in_background();
        }
        let result = self.build(rom, pace);
        let mut state = self.state();
        let at = state
            .running
            .iter()
            .position(|running| running.build.job.key == rom)
            .expect("only its own thread removes a build");
        let cancelled = state.running.remove(at).cancelled;
        let standing = match result {
            Ok(()) => Some(Standing::Current),
            Err(Stop::Failed(reason)) => Some(Standing::Failed(reason)),
            Err(Stop::Interrupted) => None,
        };
        if let Some(standing) = standing.filter(|_| !state.closing && !cancelled) {
            if let Standing::Failed(reason) = &standing {
                eprintln!(
                    "[fn64-shell] native build of {} failed: {reason}",
                    rom.display()
                );
            }
            state.phases.insert(rom.to_path_buf(), (&standing).into());
            state.standings.insert(rom.to_path_buf(), standing);
        }
        self.drive(&mut state);
        drop(state);
        self.changed.notify_all();
        (self.notify)();
    }

    fn progress(&self, rom: &Path, phase: Phase) {
        let mut state = self.state();
        if state.live(rom).is_some() {
            state.phases.insert(rom.to_path_buf(), phase);
        }
        drop(state);
        (self.notify)();
    }

    /// The build of `rom`, unless it was cancelled or everything is closing.
    fn uninterrupted<'a>(&self, state: &'a mut State, rom: &Path) -> Result<&'a mut Running, Stop> {
        if state.closing {
            return Err(Stop::Interrupted);
        }
        state.live(rom).ok_or(Stop::Interrupted)
    }

    fn build(&self, rom: &Path, pace: Pace) -> Result<(), Stop> {
        let engine = self.engine.as_ref().map_err(Clone::clone)?;
        self.progress(rom, Phase::Discovering);
        let image = RomImage::read(rom)?;
        let sha = &image.sha256;
        private_dir(&self.cache.dir(sha)).map_err(io("cannot create the native cache folder"))?;
        let _lock = self.lock_game(rom, sha)?;
        // A copy of this ROM, or another fn64, may have built it meanwhile.
        let automatic = {
            let mut state = self.state();
            let running = self.uninterrupted(&mut state, rom)?;
            running.build.job.reason.is_automatic()
        };
        match self.cache.standing(sha) {
            Standing::Current => return Ok(()),
            Standing::Failed(reason) if automatic => return Err(Stop::Failed(reason)),
            _ => {}
        }
        let result = self.compile(engine, rom, &image, pace);
        if let Err(Stop::Failed(reason)) = &result {
            if let Err(error) = self.cache.record_failure(sha, reason) {
                eprintln!("[fn64-shell] cannot record a failed native build: {error}");
            }
        }
        if !matches!(result, Err(Stop::Interrupted)) {
            if let Err(error) = std::fs::remove_dir_all(self.cache.scratch(sha)) {
                eprintln!("[fn64-shell] cannot remove a build's scratch folder: {error}");
            }
        }
        result
    }

    /// Wait until no other build of `sha` runs, in this process or another.
    fn lock_game(&self, rom: &Path, sha: &str) -> Result<File, Stop> {
        const WHAT: &str = "cannot lock the native cache folder";
        let lock = self.cache.build_lock(sha).map_err(io(WHAT))?;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(io(WHAT)(error).into()),
            }
            let mut state = self.state();
            self.uninterrupted(&mut state, rom)?;
            drop(
                self.changed
                    .wait_timeout(state, PLAY_POLL)
                    .expect("a native build worker panicked"),
            );
        }
    }

    fn compile(
        &self,
        engine: &Engine,
        rom: &Path,
        image: &RomImage,
        pace: Pace,
    ) -> Result<(), Stop> {
        let sha = &image.sha256;
        let dir = self.cache.dir(sha);
        remove_stagings(&dir).map_err(io("cannot clean the native cache folder"))?;
        let scratch = self
            .cache
            .prepare_scratch(sha)
            .map_err(io("cannot create the build scratch folder"))?;
        let staging = Staging::create(&dir).map_err(io("cannot create a staging folder"))?;
        let out = staging.0.join("game");
        let staged_rom = staging.0.join("rom.z64");
        std::fs::write(&staged_rom, &image.bytes).map_err(io("cannot stage the ROM"))?;
        let log = dir.join("build.log");
        let stderr = File::create(&log).map_err(io("cannot create the build log"))?;
        let command = engine.command(&staged_rom, &out, &scratch, self.jobs_per_worker, pace);

        let mut builder = {
            // Spawned under the lock, so a pause or shutdown sees every
            // builder, and each guard inherits only its own pipe.
            let mut state = self.state();
            while self.uninterrupted(&mut state, rom)?.build.paused {
                state = self
                    .changed
                    .wait(state)
                    .expect("a native build worker panicked");
            }
            let Guarded { builder, leash } = aot_guard::spawn(&command, stderr.into())
                .map_err(io("cannot start the native compiler"))?;
            self.uninterrupted(&mut state, rom)?.leash = Some(leash);
            builder
        };
        let stdout = builder
            .stdout
            .take()
            .expect("the builder's stdout is piped");
        let mut last = None;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            match BuildLine::parse(&line) {
                Some(BuildLine::Compiling) => self.progress(rom, Phase::Compiling),
                Some(BuildLine::Finished(record)) => last = Some(record),
                None => {}
            }
        }
        let leash = self
            .state()
            .running
            .iter_mut()
            .find(|running| running.build.job.key == rom)
            .and_then(|running| running.leash.take());
        leash.expect("only this thread removes the leash").release();
        let status = builder.wait().map_err(io("lost the native compiler"))?;
        self.uninterrupted(&mut self.state(), rom)?;
        match last {
            Some(BuildRecord::Built {
                rom_sha256,
                build_secs,
            }) if status.success() => {
                if rom_sha256 != *sha {
                    return Err(Stop::Failed(format!(
                        "the compiler built {rom_sha256}, not this ROM ({sha})"
                    )));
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
            Some(BuildRecord::Refused { reason }) => Err(Stop::Failed(format!(
                "not supported yet ({})",
                reason.replace('_', " ")
            ))),
            _ => Err(Stop::Failed(format!(
                "compiler error, see {}",
                log.display()
            ))),
        }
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

fn private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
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
    /// `play` is what this process itself runs. `notify` runs on a worker
    /// thread whenever a phase changes.
    pub fn new(
        paths: &ProfilePaths,
        knobs: NativeKnobs,
        play: Play,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let revision = engine_revision().unwrap_or_default();
        let engine = if revision.is_empty() {
            Err("this build has no native engine: run scripts/install-desktop-app.sh".to_owned())
        } else {
            Engine::open(&paths.aot_engine_dir(), revision)
        };
        let cache = Cache {
            root: paths.aot_cache_dir(),
            revision: revision.to_owned(),
        };
        let lease = crate::play_lease::lease_file(paths);
        Self::with_engine(cache, engine, lease, knobs, play, notify)
    }

    fn with_engine(
        cache: Cache,
        engine: Result<Engine, String>,
        lease: PathBuf,
        knobs: NativeKnobs,
        play: Play,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        let worker_limit = worker_count(cores);
        let shared = Shared {
            state: Mutex::new(State {
                automatic: knobs.automatic,
                play,
                ..State::default()
            }),
            changed: Condvar::new(),
            notify: Box::new(notify),
            cache,
            engine,
            lease,
            beside_game: knobs.beside_game,
            worker_limit,
            jobs_per_worker: (cores / worker_limit).max(1),
        };
        Self {
            shared: Arc::new(shared),
        }
    }

    /// Why nothing can be compiled, if so.
    pub fn unavailable(&self) -> Option<&str> {
        self.shared.engine.as_ref().err().map(String::as_str)
    }

    /// The player's setting; `None` if there is no engine to apply it to.
    pub fn automatic(&self) -> Option<bool> {
        self.unavailable()
            .is_none()
            .then(|| self.shared.state().automatic)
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
        self.shared.replan(&mut state);
        self.shared.drive(&mut state);
        drop(state);
        (self.shared.notify)();
    }

    /// Turn builds nobody asked for on or off. Off kills the running ones.
    pub fn set_automatic(&self, on: bool) {
        self.update(|state| state.automatic = on);
    }

    /// Say what this process now plays, or runs as a child.
    pub fn set_play(&self, play: Play) {
        if self.shared.state().play == play {
            return;
        }
        self.update(|state| state.play = play);
    }

    /// Learn, off this thread, where the games on the shelf stand, and build
    /// those the policy picks.
    pub fn shelve(&self, shelf: Vec<Shelved>) {
        if self.unavailable().is_some() {
            return;
        }
        let mut unknown = Vec::new();
        let mut sweep = false;
        let mut playing = false;
        self.update(|state| {
            for game in &shelf {
                if !state.phases.contains_key(&game.path) {
                    unknown.push(game.path.clone());
                }
            }
            state.shelf = shelf;
            playing = state.play != Play::Nothing;
            sweep = !playing && !std::mem::replace(&mut state.swept, true);
        });
        let shared = Arc::clone(&self.shared);
        // A failure is reported by `spawn`; the games stay without a status.
        let _ = spawn("fn64-aot-scan", move || {
            if playing {
                aot_guard::run_thread_in_background();
            }
            if sweep {
                if let Err(error) = shared.cache.sweep() {
                    eprintln!("[fn64-shell] cannot tidy the native cache: {error}");
                }
            }
            for rom in unknown {
                if shared.state().closing {
                    return;
                }
                let standing = match rom_sha256(&rom) {
                    Ok(sha) => shared.cache.standing(&sha),
                    Err(reason) => Standing::Failed(reason),
                };
                let mut state = shared.state();
                // Requested meanwhile: the build's phase is newer.
                state
                    .phases
                    .entry(rom.clone())
                    .or_insert_with(|| (&standing).into());
                state.standings.entry(rom).or_insert(standing);
                shared.replan(&mut state);
                shared.drive(&mut state);
                drop(state);
                (shared.notify)();
            }
        });
    }

    /// Build ROMs the player asked for, before any others. A failed ROM is
    /// retried.
    pub fn request(&self, roms: impl IntoIterator<Item = PathBuf>) {
        if self.unavailable().is_some() {
            return;
        }
        self.update(|state| {
            for rom in roms {
                if state.phases.get(&rom) == Some(&Phase::Ready) {
                    continue;
                }
                let order = state.requests;
                state.requests += 1;
                let known = match state.live(&rom) {
                    Some(running) => Some(&mut running.build.job),
                    None => state.waiting.iter_mut().find(|job| job.key == rom),
                };
                match known {
                    Some(job) if job.reason == Reason::Requested => {}
                    // It now goes first and outlives the automatic setting.
                    Some(job) => (job.reason, job.order) = (Reason::Requested, order),
                    None => {
                        state.phases.insert(rom.clone(), Phase::Queued);
                        state.waiting.push(Job {
                            key: rom,
                            reason: Reason::Requested,
                            order,
                        });
                    }
                }
            }
        });
    }

    pub fn phase(&self, rom: &Path) -> Option<Phase> {
        let mut state = self.shared.state();
        if state.live(rom).is_some_and(|running| running.build.paused) {
            return Some(Phase::Paused);
        }
        state.phases.get(rom).cloned()
    }

    /// Kill running builds and return the player's unfinished requests.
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
        unfinished.retain(|job| job.reason == Reason::Requested);
        unfinished.sort_by_key(|job| job.order);
        self.shared.changed.notify_all();
        // Let builds remove their staging folders before the caller execs.
        let _ = self
            .shared
            .changed
            .wait_timeout_while(state, SHUTDOWN_GRACE, |state| !state.running.is_empty());
        unfinished.into_iter().map(|job| job.key).collect()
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
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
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

        /// Builds only what is requested.
        fn manager(&self) -> AotManager {
            manager_in(self.dir.path(), REVISION, REQUESTS_ONLY, Play::Nothing)
        }

        fn automatic(&self, revision: &str) -> AotManager {
            manager_in(self.dir.path(), revision, AUTOMATIC, Play::Nothing)
        }

        fn lease(&self) -> File {
            let lease = File::create(self.dir.path().join("playing.lock")).unwrap();
            lease.lock_shared().unwrap();
            lease
        }

        fn pids(&self) -> Vec<String> {
            let started = std::fs::read_to_string(self.dir.path().join("started"));
            let started = started.unwrap_or_default();
            started.lines().map(str::to_owned).collect()
        }

        fn touch(&self, name: &str) {
            std::fs::write(self.dir.path().join(name), "").unwrap();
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

    const REQUESTS_ONLY: NativeKnobs = NativeKnobs {
        automatic: false,
        beside_game: BesideGame::Hold,
    };
    const AUTOMATIC: NativeKnobs = NativeKnobs {
        automatic: true,
        beside_game: BesideGame::Hold,
    };

    fn manager_in(bench: &Path, revision: &str, knobs: NativeKnobs, play: Play) -> AotManager {
        let engine = Engine {
            dir: bench.join("engine"),
            toolchain_bin: PathBuf::from("/usr/bin"),
        };
        let cache = Cache {
            root: bench.join("cache"),
            revision: revision.to_owned(),
        };
        let lease = bench.join("playing.lock");
        AotManager::with_engine(cache, Ok(engine), lease, knobs, play, || {})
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

    fn all_stopped(pids: &[String]) -> bool {
        !pids.is_empty() && pids.iter().all(|pid| ps("stat", pid).starts_with('T'))
    }

    fn all_gone(pids: &[String]) -> bool {
        assert!(!pids.is_empty());
        pids.iter().all(|pid| {
            let stat = ps("stat", pid);
            stat.is_empty() || stat.starts_with('Z')
        })
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A builder with a child of its own that runs until `$B/go` exists.
    const WAIT: &str = "echo $$ >> $B/started\nsleep 600 &\necho $! >> $B/started\n\
                        while [ ! -e $B/go ]; do sleep 0.01; done\nkill $!\n";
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
                name.to_string_lossy().starts_with(".build-")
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
             SHA=$(shasum -a 256 \"$ROM\" | cut -c1-64)\necho $SHA > $OUT\n{BUILT}"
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
        let game = cache.lookup(&original).expect("published");
        assert_eq!(std::fs::read_to_string(game).unwrap().trim(), original);
        assert_eq!(cache.lookup(&replacement), None);
    }

    #[test]
    fn a_build_of_another_rom_is_not_published() {
        let bench = Bench::new(&format!("echo native > $OUT\nSHA=beef\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let manager = bench.manager();
        manager.request([rom.clone()]);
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
        let limit = manager.shared.worker_limit;
        assert!((2..=4).contains(&limit));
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
            bench.dir.path().join("playing.lock"),
            AUTOMATIC,
            Play::Nothing,
            || {},
        );
        let rom = bench.rom("a.z64", 1);
        manager.request([rom.clone()]);
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        assert_eq!(manager.unavailable(), Some(error.as_str()));
        assert_eq!(manager.phase(&rom), None);
        assert_eq!(manager.automatic(), None, "no switch is shown");
        assert!(!bench.cache(REVISION).root.exists(), "nothing was touched");
    }

    #[test]
    fn played_and_added_games_are_built_unasked_and_found_ones_are_not() {
        let bench = Bench::new(&format!(
            "echo $SHA >> $B/runs\necho native > $OUT\n{BUILT}"
        ));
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
            "echo x >> $B/runs\n[ -e $B/fail ] && exit 3\necho native > $OUT\n{BUILT}"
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
            manager.set_automatic(false);
            manager.set_automatic(true);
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
    fn a_game_in_another_process_stops_a_build_where_it_is_until_it_ends() {
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let manager = bench.automatic(REVISION);
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        until("started", || bench.count("started") == 2);
        let game = bench.lease();
        until("stopped", || {
            manager.phase(&rom) == Some(Phase::Paused) && all_stopped(&bench.pids())
        });
        bench.touch("go");
        std::thread::sleep(2 * PLAY_POLL);
        assert_eq!(manager.phase(&rom), Some(Phase::Paused));
        drop(game);
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));
        assert_eq!(bench.count("started"), 2, "the same build went on");
    }

    #[test]
    fn a_game_in_this_process_shares_the_machine_only_as_the_policy_says() {
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
        let [current, other] = [("a", 1), ("b", 2)].map(|(n, fill)| bench.rom(n, fill));
        let games = shelf(&[(&current, Source::Played), (&other, Source::Played)]);
        let host = |beside_game, play| {
            let knobs = NativeKnobs {
                automatic: true,
                beside_game,
            };
            let manager = manager_in(bench.dir.path(), REVISION, knobs, play);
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
            if cfg!(target_os = "macos") {
                // Priority 4 is the background band, on efficiency cores.
                assert_eq!(ps("pri", &pid), "4");
            } else {
                assert_eq!(ps("nice", &pid), "19");
            }
        }
        bench.touch("go");
        until("both", || manager.phase(&other) == Some(Phase::Ready));
        assert_eq!(manager.phase(&current), Some(Phase::Ready));
    }

    #[test]
    fn a_request_goes_first_and_survives_the_switch_that_ends_the_rest() {
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
        let roms: Vec<PathBuf> = (0..6).map(|n| bench.rom(&format!("{n}.z64"), n)).collect();
        let manager = bench.automatic(REVISION);
        let games: Vec<_> = roms.iter().map(|rom| (rom, Source::Added)).collect();
        let limit = manager.shared.worker_limit;
        manager.shelve(shelf(&games));
        until("full pool", || bench.count("started") == 2 * limit);
        let automatic = bench.pids();
        let asked = roms.last().unwrap();
        manager.request([asked.clone()]);
        until("request started", || {
            bench.count("started") == 2 * limit + 2
        });
        let paused = roms
            .iter()
            .filter(|rom| manager.phase(rom) == Some(Phase::Paused))
            .count();
        assert_eq!(paused, 1, "it borrowed one automatic build's place");

        manager.set_automatic(false);
        for rom in &roms[..5] {
            assert_eq!(manager.phase(rom), Some(Phase::InstantReady));
        }
        until("automatic builds killed", || all_gone(&automatic));
        assert_eq!(manager.phase(asked), Some(Phase::Discovering));
        assert_eq!(manager.automatic(), Some(false));
        bench.touch("go");
        until("request done", || {
            manager.phase(asked) == Some(Phase::Ready)
        });
        assert_eq!(bench.count("started"), 2 * limit + 2, "nothing else ran");

        manager.set_automatic(true);
        until("switched on again", || {
            roms.iter()
                .all(|rom| manager.phase(rom) == Some(Phase::Ready))
        });
    }

    #[test]
    fn shutting_down_a_stopped_build_leaves_no_process() {
        let bench = Bench::new(WAIT);
        let rom = bench.rom("a.z64", 1);
        let manager = bench.manager();
        manager.request([rom.clone()]);
        until("started", || bench.count("started") == 2);
        manager.set_play(Play::Match);
        until("stopped", || all_stopped(&bench.pids()));
        assert_eq!(manager.shutdown(), [rom]);
        until("gone", || all_gone(&bench.pids()));
    }

    const HOST_DIR: &str = "AOT_TEST_HOST_DIR";
    const HOST_REPLACES_ITSELF: &str = "AOT_TEST_HOST_REPLACES_ITSELF";

    /// Not a test: the process that dies in the next one.
    #[test]
    #[ignore = "a child process of another test"]
    fn build_host() {
        let Some(dir) = std::env::var_os(HOST_DIR).map(PathBuf::from) else {
            return;
        };
        let manager = manager_in(&dir, REVISION, AUTOMATIC, Play::Nothing);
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
        fn start(bench: &Bench, replaces_itself: bool) -> Self {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "aot_manager::tests::build_host", "--ignored"])
                .env(HOST_DIR, bench.dir.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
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
    fn a_host_killed_with_its_build_stopped_leaves_no_process() {
        let bench = Bench::new(WAIT);
        bench.rom("a.z64", 1);
        for stopped in [false, true] {
            let _ = std::fs::remove_file(bench.dir.path().join("started"));
            let host = Host::start(&bench, false);
            until("started", || bench.count("started") == 2);
            let pids = bench.pids();
            let game = stopped.then(|| bench.lease());
            until("stopped", || !stopped || all_stopped(&pids));
            drop(host);
            until("gone", || all_gone(&pids));
            drop(game);
        }
    }

    /// Play replaces the home window's process, and short sessions depend on
    /// what the build had finished by then.
    #[test]
    fn a_replaced_hosts_build_dies_and_its_successor_reuses_its_shards() {
        let bench = Bench::new(&format!(
            "S=$TMPDIR/{SHARD_CACHE}\n\
             if [ -e $S/shard ]; then\n\
             ls $TMPDIR >> $B/seen; ls -A $S >> $B/seen; echo native > $OUT; {BUILT}; exit 0; fi\n\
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

        let knobs = NativeKnobs {
            automatic: true,
            beside_game: BesideGame::Background,
        };
        let game = manager_in(bench.dir.path(), REVISION, knobs, Play::Solo);
        game.shelve(shelf(&[(&rom, Source::Played)]));
        until("ready", || game.phase(&rom) == Some(Phase::Ready));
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
        assert_eq!(left, ["build.lock", "build.log", &game, &receipt]);
    }

    #[test]
    fn tidying_removes_only_dead_builds_leftovers_inside_the_cache() {
        let bench = Bench::new("");
        let cache = bench.cache(REVISION);
        let [dead, busy, link] = ["a", "b", "c"].map(|digit| digit.repeat(64));
        let outside = bench.dir.path().join("saves");
        let folder = |path: PathBuf| {
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("file"), "x").unwrap();
            path
        };
        let kept = [
            folder(cache.dir(&busy).join(".build-1-0")),
            folder(cache.scratch(&dead).join(REVISION)),
            folder(cache.dir("not a digest").join(".build-1-0")),
            folder(outside.join(".build-1-0")),
        ];
        let removed = [
            folder(cache.dir(&dead).join(".build-1-0")),
            folder(cache.root.join("scratch")),
        ];
        std::os::unix::fs::symlink(&outside, cache.dir(&link)).unwrap();
        std::os::unix::fs::symlink(&outside, cache.dir(&dead).join(".build-2-0")).unwrap();
        let lock = cache.build_lock(&busy).unwrap();
        lock.try_lock().unwrap();
        cache.sweep().unwrap();
        for path in kept {
            assert!(path.join("file").exists(), "{}", path.display());
        }
        for path in removed {
            assert!(!path.exists(), "{}", path.display());
        }
        // Without a cache there is nothing to do.
        Cache {
            root: bench.dir.path().join("absent"),
            revision: String::new(),
        }
        .sweep()
        .unwrap();
    }

    #[test]
    fn worker_count_stays_between_two_and_four() {
        assert_eq!([1, 8, 12, 15, 64].map(worker_count), [2, 2, 3, 3, 4]);
    }
}
