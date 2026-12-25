//! Build a private field probe, or desktop shell, for one normalized ROM.

use super::gate_rom_recompile::build_profile::BuildProfile;
use clap::{Parser, ValueEnum};
use std::ffi::OsString;
use std::path::PathBuf;

/// The compiler for fixed turns in resident gaps and overlay images.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(super) enum ShardBackend {
    #[default]
    Rust,
    /// Experimental C99 operations with a Rust Block-clock host.
    C,
}

/// The library the generated program links and runs in.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(super) enum Host {
    /// Headless K10 field probe.
    #[default]
    Probe,
    /// The desktop shell, from `scripts/build-aot-gate.sh --shell`.
    Shell,
}

/// What to do with code discovery places outside the resident bank.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(super) enum OverlayPolicy {
    /// Admit only ROMs whose whole program is the resident bank.
    #[default]
    Refuse,
    /// Compile the resident bank and leave every overlay to the
    /// dynamic-mapped runtime. Live-word checks keep the bank from running
    /// over replaced code.
    Dynamic,
    /// Compile the resident bank and every overlay image discovery can bound.
    /// The runtime runs an image natively while the SHA-256 of live memory
    /// matches it, and the dynamic-mapped runtime covers the rest.
    Native,
}

impl OverlayPolicy {
    /// As given to `--overlays`, for the build record.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Refuse => "refuse",
            Self::Dynamic => "dynamic",
            Self::Native => "native",
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "fn64-discover build-aot-probe")]
pub(super) struct Args {
    #[arg(long)]
    pub(super) rom: PathBuf,
    #[arg(long, value_enum, default_value = "probe")]
    pub(super) host: Host,
    /// Cargo JSON from the release build of the host library.
    #[arg(long)]
    pub(super) probe_artifacts: PathBuf,
    /// Fixed-turn compiler. Proven resident shards always use Rust.
    #[arg(long, value_enum, default_value = "rust")]
    pub(super) shard_backend: ShardBackend,
    /// Direct rustc preset for the generated shards and driver.
    #[arg(long, value_enum, default_value = "gate")]
    pub(super) profile: BuildProfile,
    #[arg(long, value_enum, default_value = "refuse")]
    pub(super) overlays: OverlayPolicy,
    /// A validated boot-capture receipt whose direct-mapped code pages are
    /// compiled as guarded native images. Cold discovery never sees it.
    #[arg(long)]
    pub(super) boot_capture: Option<PathBuf>,
    /// Lab calibration cap: maximum captured code words to compile (default 32 Ki).
    #[arg(long)]
    pub(super) capture_words: Option<usize>,
    /// Lab calibration cap: maximum captured images to compile (default 64).
    #[arg(long)]
    pub(super) capture_images: Option<usize>,
    /// Private observed code store directory (`observed/` with `plan.json` or
    /// `index.json` plus `pages/*.bin`) compiled as guarded `PlayObserved`
    /// native images strictly after proven overlays.
    #[arg(long)]
    pub(super) observed_store: Option<PathBuf>,
    /// Maximum `PlayObserved` words to compile (default 256 Ki).
    #[arg(long)]
    pub(super) observed_words: Option<usize>,
    /// Maximum `PlayObserved` images to compile (default 256).
    #[arg(long)]
    pub(super) observed_images: Option<usize>,
    /// Print one JSON stage line per build phase before the final record.
    #[arg(long)]
    pub(super) progress: bool,
    /// Print a structured preparation phase timing breakdown and rendered shard
    /// source digest to stderr.
    #[arg(long)]
    pub(super) prep_timings: bool,
    /// Reuse exact clean, non-PGO driver links in the private shard cache's parent.
    #[arg(long)]
    pub(super) driver_cache: bool,
    /// Validate an exact hit without compiling. Report cache_miss if a build slot is needed.
    #[arg(long, requires = "driver_cache")]
    pub(super) cache_only: bool,
    /// Call every bank through the taps of `build-aot-gate.sh --k10 --turn-check`.
    #[arg(long, conflicts_with = "driver_cache")]
    pub(super) turn_check: bool,
    /// A new private executable outside the checkout.
    #[arg(long)]
    pub(super) out: PathBuf,
}

pub fn run(args: Vec<OsString>) -> Result<(), crate::CommandError> {
    let args = Args::parse_from(std::iter::once(OsString::from("build-aot-probe")).chain(args));
    if args.shard_backend == ShardBackend::C
        && (args.overlays != OverlayPolicy::Native || args.driver_cache)
    {
        return Err(crate::CommandError::Message(
            "--shard-backend c needs --overlays native and does not support --driver-cache"
                .to_owned(),
        ));
    }
    if args.driver_cache && args.host == Host::Shell {
        return Err(crate::CommandError::Message(
            "--driver-cache stamps K10 builds only".to_owned(),
        ));
    }
    if args.turn_check && args.host == Host::Shell {
        return Err(crate::CommandError::Message(
            "--turn-check is for the field probe only".to_owned(),
        ));
    }
    if args.boot_capture.is_some() && args.overlays != OverlayPolicy::Native {
        return Err(crate::CommandError::Message(
            "--boot-capture needs --overlays native".to_owned(),
        ));
    }
    if args.boot_capture.is_some() && args.driver_cache {
        return Err(crate::CommandError::Message(
            "--boot-capture builds are ineligible for --driver-cache".to_owned(),
        ));
    }
    if (args.capture_words.is_some() || args.capture_images.is_some())
        && args.boot_capture.is_none()
    {
        return Err(crate::CommandError::Message(
            "--capture-words/--capture-images require --boot-capture".to_owned(),
        ));
    }
    if args.observed_store.is_some() && args.overlays != OverlayPolicy::Native {
        return Err(crate::CommandError::Message(
            "--observed-store needs --overlays native".to_owned(),
        ));
    }
    if args.observed_store.is_some() && args.driver_cache {
        return Err(crate::CommandError::Message(
            "--observed-store builds are ineligible for --driver-cache".to_owned(),
        ));
    }
    if (args.observed_words.is_some() || args.observed_images.is_some())
        && args.observed_store.is_none()
    {
        return Err(crate::CommandError::Message(
            "--observed-words/--observed-images require --observed-store".to_owned(),
        ));
    }
    super::gate_rom_recompile::field_probe::build(args).map_err(crate::CommandError::Message)
}
