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
//! aot-cache/<rom sha256>/failed.json              why this engine has none to run
//! aot-cache/<rom sha256>/starting                 see [`crate::native_start`]
//! aot-cache/<rom sha256>/scratch/<revision>/      an unfinished build's shards
//! ```
//!
//! What to build and when is decided by [`crate::aot_policy`]; this module
//! builds, publishes and cleans up. A game keeps one build: the next engine's
//! replaces it once published. Nothing outside `aot-cache` is ever deleted, and
//! no link inside it is followed: see [`Cache::own`].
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
use crate::profile_paths::ProfilePaths;
use crate::profile_state::{Lease, ProfileState};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// How soon builds notice what another window of the profile does.
pub const PLAY_POLL: Duration = Duration::from_millis(250);
const RECEIPT_SCHEMA: &str = "fn64.native-game.v1";
const BUILDER: &str = "fn64-discover";
const HOST_RECORDS: &str = "shell.jsonl";
const ENGINE_MANIFEST: &str = "engine.json";
const FAILURE_SCHEMA: &str = "fn64.native-game-failure.v1";
const STAGING_PREFIX: &str = ".build-";
/// Held while building or cleaning up a game.
const BUILD_LOCK: &str = "build.lock";
/// Held while replacing a finished game, and while starting it.
const PUBLISH_LOCK: &str = "publish.lock";
/// The builder's `--overlays` and `--profile`. Changing one makes every
/// earlier build another engine's.
const OVERLAYS: &str = "dynamic";
const PROFILE: &str = "play-native";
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

/// What a build is a build by. The builder reports it, receipts and failures
/// record it, and only an equal one counts for this process. Records from
/// before profile and overlays were kept are another engine's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Identity {
    engine_revision: String,
    #[serde(default)]
    profile: String,
    #[serde(default)]
    overlays: String,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    schema: String,
    #[serde(flatten)]
    identity: Identity,
    executable_sha256: String,
    build_secs: f64,
}

#[derive(Serialize, Deserialize)]
struct FailureRecord {
    schema: String,
    #[serde(flatten)]
    identity: Identity,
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

    /// Left by a process that is starting `sha`'s native game.
    fn starting(&self, sha: &str) -> PathBuf {
        self.dir(sha).join("starting")
    }

    fn identity(&self) -> Identity {
        Identity {
            engine_revision: self.revision.clone(),
            profile: PROFILE.to_owned(),
            overlays: OVERLAYS.to_owned(),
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

    fn standing(&self, sha: &str) -> Standing {
        let failure = std::fs::read(self.failure(sha))
            .ok()
            .and_then(|text| serde_json::from_slice::<FailureRecord>(&text).ok())
            .filter(|failure| {
                failure.schema == FAILURE_SCHEMA && failure.identity == self.identity()
            });
        match failure {
            // First: a build that crashed at the start is still there.
            Some(failure) => Standing::Failed(failure.reason),
            None if self.lookup(sha).is_some() => Standing::Current,
            None if self.read_receipt(sha).is_some() => Standing::Stale,
            None => Standing::Missing,
        }
    }

    fn record_failure(&self, sha: &str, reason: &str) -> std::io::Result<()> {
        use std::io::Write as _;
        let record = FailureRecord {
            schema: FAILURE_SCHEMA.to_owned(),
            identity: self.identity(),
            reason: reason.to_owned(),
        };
        new_file(&self.failure(sha))?.write_all(&serde_json::to_vec_pretty(&record)?)
    }

    /// The builder's `TMPDIR` for `sha`, holding only shards this engine
    /// finished in an interrupted build. Needs the build lock.
    fn prepare_scratch(&self, sha: &str) -> std::io::Result<PathBuf> {
        let current = self.scratch(sha).join(&self.revision);
        self.own(&current)?;
        self.prune_scratch(sha)?;
        Ok(current)
    }

    /// Leave only finished shards of this engine in `sha`'s scratch folder.
    fn prune_scratch(&self, sha: &str) -> std::io::Result<()> {
        let all = self.scratch(sha);
        let current = all.join(&self.revision);
        let shards = current.join(SHARD_CACHE);
        if exists(&all)? {
            self.own(&all)?;
            remove_children(&all, |name, _| name != self.revision.as_str())?;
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
        remove_children(&self.root, |name, _| name == "scratch")?;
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
                self.prune_scratch(sha)
            }
            Err(TryLockError::WouldBlock) => Ok(()),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// The native game for `sha`, if this engine built it and it is intact.
    fn lookup(&self, sha: &str) -> Option<PathBuf> {
        let receipt = self.read_receipt(sha)?;
        if receipt.schema != RECEIPT_SCHEMA || receipt.identity != self.identity() {
            return None;
        }
        let executable = self.executable(sha);
        let bytes = std::fs::read(&executable).ok()?;
        (hex_digest(&bytes) == receipt.executable_sha256).then_some(executable)
    }

    /// Move a finished build into place. The receipt goes last and names the
    /// executable's digest, so an interrupted publish is a miss. It is written
    /// first, so a full disk leaves the earlier build alone.
    fn publish(&self, sha: &str, built: &Path, build_secs: f64) -> std::io::Result<()> {
        let receipt = Receipt {
            schema: RECEIPT_SCHEMA.to_owned(),
            identity: self.identity(),
            executable_sha256: hex_digest(&std::fs::read(built)?),
            build_secs,
        };
        let staged = built.with_extension("json");
        std::fs::write(&staged, serde_json::to_vec_pretty(&receipt)?)?;
        // Without it: a launch verifies the old build, this replaces it, and
        // the launch then starts the new one unverified.
        let lock = self.lock_file(sha, PUBLISH_LOCK)?;
        lock.lock()?;
        std::fs::rename(built, self.executable(sha))?;
        std::fs::rename(staged, self.receipt(sha))?;
        for outdated in [self.failure(sha), self.starting(sha)] {
            if let Err(error) = remove_if_there(&outdated) {
                eprintln!("[fn64-shell] cannot forget an earlier build's failure: {error}");
            }
        }
        Ok(())
    }

    /// The native game for `sha`, held for a launch: it cannot be replaced
    /// before the caller becomes it, which closes the lock, or gives up. If it
    /// crashed at its last start it is not offered until it is built again.
    fn hold_for_launch(&self, sha: &str) -> std::io::Result<Option<Launch>> {
        use std::io::Write as _;
        if self.read_receipt(sha).is_none() {
            return Ok(None);
        }
        let lock = self.lock_file(sha, PUBLISH_LOCK)?;
        lock.lock()?;
        let marker = self.starting(sha);
        if crate::native_start::crashed(&marker) && self.lookup(sha).is_some() {
            self.record_failure(sha, "it crashed before the game started")?;
            remove_if_there(&marker)?;
        }
        if self.standing(sha) != Standing::Current {
            return Ok(None);
        }
        write!(new_file(&marker)?, "{}", std::process::id())?;
        Ok(Some(Launch {
            game: self.executable(sha),
            marker,
            _lock: lock,
        }))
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
    ) -> Option<Launch> {
        if installed == Some(sha) {
            crate::native_start::begin(&self.starting(sha));
            return None;
        }
        // An unknown executable could be the game itself.
        let current_exe = current_exe?;
        let launch = self
            .hold_for_launch(sha)
            .inspect_err(|error| {
                eprintln!("[fn64-shell] using the dynamic engine: {error}");
            })
            .ok()??;
        let game = &launch.game;
        if !same_file(current_exe, game) {
            return Some(launch);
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
        }
        None
    }
}

/// A native game about to be started.
pub struct Launch {
    pub game: PathBuf,
    marker: PathBuf,
    /// See [`Cache::publish`].
    _lock: File,
}

impl Launch {
    /// It was not started after all.
    pub fn give_up(&self) {
        if let Err(error) = remove_if_there(&self.marker) {
            eprintln!("[fn64-shell] cannot forget a native start: {error}");
        }
    }
}

fn is_sha256(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn remove_stagings(game: &Path) -> std::io::Result<()> {
    remove_children(game, |name, _| {
        name.to_str()
            .is_some_and(|name| name.starts_with(STAGING_PREFIX))
    })
}

/// Remove the entries of `folder` that `unwanted` accepts, told each one's name
/// and whether it is a folder. A link is removed, never what it leads to.
/// `folder` itself must be [`Cache::own`].
fn remove_children(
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
fn exists(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn remove_if_there(file: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// An empty file at `path` in place of what was there. Opening the old one
/// would write through a link.
fn new_file(path: &Path) -> std::io::Result<File> {
    remove_if_there(path)?;
    File::options().write(true).create_new(true).open(path)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The cached native game for `rom`, or `None` to run it dynamically.
pub fn native_executable(paths: &ProfilePaths, rom: &Path) -> Option<Launch> {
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
            .args(["--overlays", OVERLAYS, "--profile", PROFILE])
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
    /// Being killed; its thread has yet to notice. The game may already wait
    /// for its next turn.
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
    /// The player's switch, as last read.
    automatic: bool,
    /// Set in this window but not saved, which overrides the saved one.
    unsaved_automatic: Option<bool>,
    /// What this process plays, or runs as a child.
    play: Play,
    /// Tells the other windows of a match run from this one.
    match_lease: Option<Lease>,
    /// The most demanding play on the profile, as last read.
    profile_play: Play,
    /// Threads still finding out where games stand.
    scans: usize,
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

    /// Kill the build of `rom`, if there is one, and return its job.
    fn kill(&mut self, rom: &Path) -> Option<Job<PathBuf>> {
        let running = self.live(rom)?;
        running.cancelled = true;
        if let Some(leash) = &mut running.leash {
            leash.kill();
        }
        Some(running.build.job.clone())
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
    profile: ProfileState,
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

    /// Look again at what all windows of the profile share, and do what the
    /// policy says about it. Builds only start, go on to compile and publish
    /// right after this, under the same lock. Returns whether anything changed.
    fn advance(self: &Arc<Self>, state: &mut State) -> bool {
        let unknown = |what: &str, error: std::io::Error| {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("[fn64-shell] native builds cannot tell {what}: {error}"));
        };
        state.profile_play = self.profile.play(state.play).unwrap_or_else(|error| {
            unknown("whether a game is running, so they wait", error);
            Play::Match
        });
        match state
            .unsaved_automatic
            .map_or_else(|| self.profile.automatic(), Ok)
        {
            Ok(on) => state.automatic = on,
            Err(error) => unknown("whether they are switched off", error),
        }
        self.replan(state);
        self.drive(state)
    }

    /// Queue the automatic builds the shelf calls for.
    fn replan(&self, state: &mut State) {
        // A process that cannot run them leaves the player's button alone.
        if !aot_policy::automatic_may_run(self.rules(state), state.play) {
            return;
        }
        let waiting = state.waiting.iter().enumerate();
        let waiting: HashMap<_, _> = waiting.map(|(at, job)| (job.key.clone(), at)).collect();
        for (order, game) in std::mem::take(&mut state.shelf).into_iter().enumerate() {
            let order = order as u64;
            if let Some(at) = waiting.get(&game.path) {
                let job = &mut state.waiting[*at];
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
        let steps = aot_policy::decide(self.rules(state), state.profile_play, &ready, &live);
        let changed = !steps.is_empty();
        for step in steps {
            match step {
                Step::Start(rom, pace) => self.start(state, &rom, pace),
                Step::PutBack(rom) => {
                    let job = state.kill(&rom).expect("only live builds are put back");
                    state.waiting.push(job);
                    state.phases.insert(rom, Phase::Queued);
                }
                Step::Cancel(rom) => {
                    state.waiting.retain(|job| job.key != rom);
                    state.kill(&rom);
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

    fn start(self: &Arc<Self>, state: &mut State, rom: &Path, pace: Pace) {
        let waiting = state.waiting.iter().position(|job| job.key == rom);
        let job = state.waiting.remove(waiting.expect("started builds wait"));
        state.running.push(Running {
            build: Build { job, pace },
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
            // Published before the kill reached it: no need for another turn.
            Ok(()) => {
                state.waiting.retain(|job| job.key != rom);
                Some(Standing::Current)
            }
            Err(Stop::Failed(reason)) if !cancelled => Some(Standing::Failed(reason)),
            Err(_) => None,
        };
        if let Some(standing) = standing.filter(|_| !state.closing) {
            if let Standing::Failed(reason) = &standing {
                eprintln!(
                    "[fn64-shell] native build of {} failed: {reason}",
                    rom.display()
                );
            }
            state.phases.insert(rom.to_path_buf(), (&standing).into());
            state.standings.insert(rom.to_path_buf(), standing);
        }
        self.advance(&mut state);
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

    fn build(self: &Arc<Self>, rom: &Path, pace: Pace) -> Result<(), Stop> {
        let engine = self.engine.as_ref().map_err(Clone::clone)?;
        self.progress(rom, Phase::Discovering);
        let image = RomImage::read(rom)?;
        let sha = &image.sha256;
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
        let lock = self.cache.lock_file(sha, BUILD_LOCK).map_err(io(WHAT))?;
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

    /// Forget the builder's processes, for the caller to drop.
    fn take_leash(&self, rom: &Path) -> Option<Leash> {
        let mut state = self.state();
        let mut running = state.running.iter_mut();
        running
            .find(|running| running.build.job.key == rom)
            .and_then(|running| running.leash.take())
    }

    fn compile(
        self: &Arc<Self>,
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
        let stderr = new_file(&log).map_err(io("cannot create the build log"))?;
        let command = engine.command(&staged_rom, &out, &scratch, self.jobs_per_worker, pace);

        let mut builder = {
            // Spawned under the lock, so a kill or shutdown sees every
            // builder, and each guard inherits only its own pipe.
            let mut state = self.state();
            self.advance(&mut state);
            self.uninterrupted(&mut state, rom)?;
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
        std::thread::scope(|scope| {
            // The end of its output says nothing about the builder: a compiler
            // it left behind can hold the pipe open, and the builder can close
            // it and go on. So its exit is awaited beside it, and whatever is
            // left of the group dies before the builder is reaped below.
            let end = std::thread::Builder::new().spawn_scoped(scope, || {
                aot_guard::wait_for_exit(&builder);
                drop(self.take_leash(rom));
            });
            if let Err(error) = end {
                eprintln!("[fn64-shell] cannot watch a native build: {error}");
                drop(self.take_leash(rom));
            }
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                match BuildLine::parse(&line) {
                    Some(BuildLine::Compiling) => self.progress(rom, Phase::Compiling),
                    Some(BuildLine::Finished(record)) => last = Some(record),
                    None => {}
                }
            }
        });
        let status = builder.wait().map_err(io("lost the native compiler"))?;
        {
            let mut state = self.state();
            self.advance(&mut state);
            self.uninterrupted(&mut state, rom)?;
        }
        match last {
            Some(BuildRecord::Built {
                rom_sha256,
                identity,
                dirty,
                build_secs,
            }) if status.success() => {
                if rom_sha256 != *sha {
                    return Err(Stop::Failed(format!(
                        "the compiler built {rom_sha256}, not this ROM ({sha})"
                    )));
                }
                if identity != self.cache.identity() || dirty != "false" {
                    return Err(Stop::Failed(format!(
                        "the compiler is not this engine's: it reports {identity:?}, dirty {dirty}"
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
    Built {
        rom_sha256: String,
        identity: Identity,
        dirty: String,
        build_secs: f64,
    },
    Refused {
        reason: String,
    },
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
        // What an older builder does not report cannot match either.
        let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
        match value["schema"].as_str()? {
            "fn64.aot-probe.stage.v1" => (value["stage"] == "compiling").then_some(Self::Compiling),
            "fn64.aot-probe.build.v1" => Some(Self::Finished(match value["status"].as_str()? {
                "built" => BuildRecord::Built {
                    rom_sha256: text("rom_sha256"),
                    identity: Identity {
                        engine_revision: text("fn64_sha"),
                        profile: text("profile"),
                        overlays: text("overlays"),
                    },
                    dirty: text("dirty"),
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
        let profile = ProfileState::new(paths, config_file);
        Self::with_engine(cache, engine, profile, beside_game, play, notify)
    }

    fn with_engine(
        cache: Cache,
        engine: Result<Engine, String>,
        profile: ProfileState,
        beside_game: BesideGame,
        play: Play,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        let worker_limit = worker_count(cores);
        let shared = Shared {
            state: Mutex::new(State {
                automatic: profile.automatic().unwrap_or_default(),
                play,
                ..State::default()
            }),
            changed: Condvar::new(),
            notify: Box::new(notify),
            cache,
            engine,
            profile,
            beside_game,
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
        self.shared.advance(&mut state);
        drop(state);
        (self.shared.notify)();
    }

    /// Turn builds nobody asked for on or off, in every window of the profile.
    /// Off kills the running ones. If it cannot be saved, it holds in this one.
    pub fn set_automatic(&self, on: bool) -> std::io::Result<()> {
        let saved = self.shared.profile.set_automatic(on);
        self.update(|state| state.unsaved_automatic = saved.is_err().then_some(on));
        saved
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

    /// Whether a build runs or may be about to. Not if all of them wait for
    /// another window's game.
    pub fn working(&self) -> bool {
        let state = self.shared.state();
        state.scans > 0 || !state.running.is_empty()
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
            for rom in unknown {
                if shared.state().closing {
                    break;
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
                shared.advance(&mut state);
                drop(state);
                (shared.notify)();
            }
            shared.state().scans -= 1;
        });
        // Reported by `spawn`; the games stay without a status.
        if scan.is_err() {
            self.shared.state().scans -= 1;
        }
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
        self.shared.state().phases.get(rom).cloned()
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
    use std::os::unix::fs::{symlink, PermissionsExt as _};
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

        fn profile(&self) -> ProfileState {
            profile_in(self.dir.path())
        }

        /// Another window's game.
        fn lease(&self) -> Lease {
            self.profile().enter(Play::Solo).unwrap()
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

    fn profile_in(bench: &Path) -> ProfileState {
        let paths = ProfilePaths::resolve(Some(bench));
        ProfileState::new(&paths, Some(bench.join("fn64.toml")))
    }

    fn manager_in(bench: &Path, revision: &str, beside: BesideGame, play: Play) -> AotManager {
        let engine = Engine {
            dir: bench.join("engine"),
            toolchain_bin: PathBuf::from("/usr/bin"),
        };
        let cache = Cache {
            root: bench.join("cache"),
            revision: revision.to_owned(),
        };
        AotManager::with_engine(cache, Ok(engine), profile_in(bench), beside, play, || {})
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
    /// Reports what this engine should, except what the script has set.
    const BUILT: &str = r#"echo "{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"$SHA\",\"build_secs\":1.5,\"fn64_sha\":\"${REV-$(basename $TMPDIR)}\",\"dirty\":\"${DIRTY-false}\",\"profile\":\"${PROFILE-play-native}\",\"overlays\":\"${OVERLAYS-dynamic}\"}""#;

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
    fn a_build_reported_as_anything_else_is_not_published() {
        let bench = Bench::new(&format!("echo native > $OUT\n. $B/claims\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let manager = bench.manager();
        for claim in [
            "SHA=beef",
            "REV=other",
            "REV=",
            "DIRTY=true",
            "PROFILE=play-o2",
            "OVERLAYS=refuse",
            "OVERLAYS=",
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
        receipt.as_object_mut().unwrap().remove("overlays");
        std::fs::write(cache.receipt(&sha), receipt.to_string()).unwrap();
        assert_eq!(cache.standing(&sha), Standing::Stale);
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
            bench.profile(),
            BesideGame::Hold,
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
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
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
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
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
        until("ready", || drawer.phase(&twin) == Some(Phase::Ready));
    }

    #[test]
    fn a_match_run_from_one_window_stops_the_builds_of_all() {
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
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
            peer.phase(&asked) == Some(Phase::Ready) && solo.phase(&played) == Some(Phase::Ready)
        });
    }

    #[test]
    fn nothing_starts_when_nobody_can_tell_whether_a_match_runs() {
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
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
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
        let [auto, asked] = [("a", 1), ("b", 2)].map(|(name, fill)| bench.rom(name, fill));
        let one = bench.automatic(REVISION);
        let other = bench.automatic(REVISION);
        other.shelve(shelf(&[(&auto, Source::Played)]));
        until("started", || bench.count("started") == 2);
        let automatic = bench.pids();
        other.request([asked.clone()]);
        until("both started", || bench.count("started") == 4);
        one.set_automatic(false).unwrap();
        until("killed", || all_gone(&automatic));
        assert_eq!(other.automatic(), Some(false));
        assert_eq!(other.phase(&auto), Some(Phase::InstantReady));
        bench.touch("go");
        until("request", || other.phase(&asked) == Some(Phase::Ready));
        assert_eq!(bench.count("started"), 4);

        // Not saved: this window still obeys the player.
        std::fs::write(bench.dir.path().join("fn64.toml"), "native = [").unwrap();
        assert!(one.set_automatic(true).is_err());
        assert_eq!(one.automatic(), Some(true));
        assert_eq!(other.automatic(), Some(false), "keeps what it last read");
    }

    /// The player may only ever start games from scripts, one after another.
    #[test]
    fn a_closed_game_is_built_alone_and_gives_way_to_the_next() {
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let close = || {
            let closed = manager_in(bench.dir.path(), REVISION, BesideGame::Hold, Play::Closed);
            closed.shelve(shelf(&[(&rom, Source::Played)]));
            closed
        };
        let closed = close();
        until("started", || bench.count("started") == 2);
        assert!(closed.working());
        for pid in bench.pids() {
            // The kernel may raise a process for an instant as it wakes.
            until("in the background", || in_background(&pid));
        }
        let next = bench.lease();
        until("gave way", || !closed.working());
        assert!(all_gone(&bench.pids()));
        assert!(
            !until_settled(&close(), &rom),
            "nor does it start beside a game"
        );
        drop(next);
        drop(closed);

        bench.touch("go");
        assert!(until_settled(&close(), &rom));
        let sha = rom_sha256(&rom).unwrap();
        assert_eq!(bench.cache(REVISION).standing(&sha), Standing::Current);

        // Switched off, there is nothing to stay for.
        let other = bench.rom("b.z64", 2);
        bench.profile().set_automatic(false).unwrap();
        let off = close();
        off.shelve(shelf(&[(&other, Source::Played)]));
        assert!(!until_settled(&off, &other));
        assert_eq!(off.phase(&other), Some(Phase::InstantReady));
        assert_eq!(bench.count("started"), 4);
    }

    /// Wait as the closed game's process does. Returns whether `rom` is built.
    fn until_settled(manager: &AotManager, rom: &Path) -> bool {
        until("settled", || !manager.working());
        manager.phase(rom) == Some(Phase::Ready)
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
            for end in ["kill -9 $$", &format!("echo native > $OUT\n{BUILT}")] {
                let bench = Bench::new(&format!(
                    "sleep 600 {output} 2>&1 &\necho $! >> $B/started\n{end}"
                ));
                let rom = bench.rom("a.z64", 1);
                let manager = bench.manager();
                manager.request([rom.clone()]);
                until("over", || {
                    matches!(manager.phase(&rom), Some(Phase::Failed(_) | Phase::Ready))
                });
                assert!(all_gone(&bench.pids()), "{output:?} {end}");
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
        let bench = Bench::new(&format!("{WAIT}echo native > $OUT\n{BUILT}"));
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

        let game = bench.beside_a_game(BesideGame::Background);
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
        assert_eq!(
            left,
            [BUILD_LOCK, "build.log", &game, &receipt, PUBLISH_LOCK]
        );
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
            folder(cache.scratch(&dead).join(REVISION).join(SHARD_CACHE)),
            folder(cache.dir("not a digest").join(".build-1-0")),
            folder(outside.join(".build-1-0")),
        ];
        let removed = [
            folder(cache.dir(&dead).join(".build-1-0")),
            // Nobody may ever build this game again.
            folder(cache.scratch(&dead).join("old engine")),
            folder(cache.scratch(&dead).join(REVISION).join("half-linked")),
            folder(cache.root.join("scratch")),
        ];
        symlink(&outside, cache.dir(&link)).unwrap();
        symlink(&outside, cache.dir(&dead).join(".build-2-0")).unwrap();
        let lock = cache.lock_file(&busy, BUILD_LOCK).unwrap();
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
    fn a_link_in_the_cache_is_never_followed_to_write_or_delete() {
        for level in [
            "root", "game", "scratch", "revision", "shards", "log", "failure", "lock",
        ] {
            let bench = Bench::new(&format!("[ -e $B/fail ] && exit 3\necho x > $OUT\n{BUILT}"));
            let rom = bench.rom("a.z64", 1);
            let sha = rom_sha256(&rom).unwrap();
            let cache = bench.cache(REVISION);
            let outside = bench.dir.path().join("saves");
            let scratch = cache.scratch(&sha).join(REVISION);
            let (link, victim, followed) = match level {
                "root" => (cache.root.clone(), "scratch/data", false),
                "game" => (cache.dir(&sha), ".build-old/data", false),
                "scratch" => (cache.scratch(&sha), "slot/data", false),
                "revision" => (scratch, "slot/data", false),
                "shards" => (scratch.join(SHARD_CACHE), "slot/data", false),
                "log" => (cache.dir(&sha).join("build.log"), "save", true),
                "failure" => (cache.failure(&sha), "save", true),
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
                level == "log",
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

    /// Not a test: the native game the next one starts.
    #[test]
    #[ignore = "a child process of another test"]
    fn native_game() {
        let Some(dir) = std::env::var_os(HOST_DIR).map(PathBuf::from) else {
            return;
        };
        let sha = "a".repeat(64);
        let cache = Cache {
            root: dir.join("cache"),
            revision: REVISION.to_owned(),
        };
        if std::env::var_os(HOST_REPLACES_ITSELF).is_some() {
            let launch = cache.relaunch_target(&sha, None, Some(&dir)).unwrap();
            // The process that found the marker's game becomes it.
            let error = Command::new(std::env::current_exe().unwrap())
                .args(std::env::args_os().skip(1))
                .env_remove(HOST_REPLACES_ITSELF)
                .exec();
            launch.give_up();
            panic!("cannot become the game: {error}");
        }
        assert!(cache.relaunch_target(&sha, Some(&sha), None).is_none());
        std::fs::write(dir.join("booting"), "").unwrap();
        until("told", || dir.join("go").exists());
        match std::fs::read_to_string(dir.join("go")).unwrap().as_str() {
            "abort" => std::process::abort(),
            "panic" => panic!("EntryNotAdmitted"),
            "start" => {
                crate::native_start::over();
                std::process::abort();
            }
            _ => std::thread::sleep(Duration::from_secs(600)),
        }
    }

    #[test]
    fn a_native_game_that_crashes_before_it_starts_is_not_chosen_again() {
        for (end, crashed) in [
            ("abort", true),
            ("panic", true),
            ("KILL", true),
            ("start", false),
            ("INT", false),
            ("TERM", false),
            ("HUP", false),
        ] {
            let bench = Bench::new("");
            let cache = bench.cache(REVISION);
            let sha = "a".repeat(64);
            let built = bench.dir.path().join("built");
            cache.own(&cache.dir(&sha)).unwrap();
            std::fs::write(&built, "game").unwrap();
            cache.publish(&sha, &built, 1.0).unwrap();
            let app = bench.dir.path().join("app");
            let next = || cache.relaunch_target(&sha, None, Some(&app));

            let mut game = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "aot_manager::tests::native_game", "--ignored"])
                .env(HOST_DIR, bench.dir.path())
                .env(HOST_REPLACES_ITSELF, "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            until("booting", || bench.dir.path().join("booting").exists());
            assert!(cache.starting(&sha).exists(), "{end}");
            std::fs::write(bench.dir.path().join("told"), end).unwrap();
            std::fs::rename(bench.dir.path().join("told"), bench.dir.path().join("go")).unwrap();
            if end.chars().all(char::is_uppercase) {
                let signal = format!("-{end}");
                let mut kill = Command::new("/bin/kill");
                kill.args([&signal, &game.id().to_string()]);
                assert!(kill.status().unwrap().success());
            }
            assert!(!game.wait().unwrap().success());

            let launch = next();
            assert_eq!(launch.is_none(), crashed, "{end}");
            launch.inspect(Launch::give_up);
            if crashed {
                assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
                assert!(next().is_none(), "for good");
                // Until it is built again.
                std::fs::write(&built, "better").unwrap();
                cache.publish(&sha, &built, 1.0).unwrap();
                assert!(next().is_some());
            }
        }
    }

    #[test]
    fn a_game_still_starting_in_another_window_has_not_crashed() {
        let bench = Bench::new("");
        let cache = bench.cache(REVISION);
        let sha = "a".repeat(64);
        cache.own(&cache.dir(&sha)).unwrap();
        let built = bench.dir.path().join("built");
        std::fs::write(&built, "game").unwrap();
        cache.publish(&sha, &built, 1.0).unwrap();
        let app = bench.dir.path().join("app");
        let first = cache.relaunch_target(&sha, None, Some(&app));
        assert!(first.is_some());
        drop(first);
        assert!(cache.relaunch_target(&sha, None, Some(&app)).is_some());
    }

    #[test]
    fn worker_count_stays_between_two_and_four() {
        assert_eq!([1, 8, 12, 15, 64].map(worker_count), [2, 2, 3, 3, 4]);
    }
}
