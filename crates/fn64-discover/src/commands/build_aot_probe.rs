//! Build a private field probe for one normalized ROM.

use super::gate_rom_recompile::build_profile::BuildProfile;
use clap::Parser;
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "fn64-discover build-aot-probe")]
pub(super) struct Args {
    #[arg(long)]
    pub(super) rom: PathBuf,
    /// Cargo JSON from the release build of tools/k10-probe (library and binary).
    #[arg(long)]
    pub(super) probe_artifacts: PathBuf,
    /// Direct rustc preset for the generated shards and driver.
    #[arg(long, value_enum, default_value = "gate")]
    pub(super) profile: BuildProfile,
    /// Reuse exact clean, non-PGO driver links in the private shard cache's parent.
    #[arg(long)]
    pub(super) driver_cache: bool,
    /// Validate an exact hit without compiling. Report cache_miss if a build slot is needed.
    #[arg(long, requires = "driver_cache")]
    pub(super) cache_only: bool,
    /// A new private executable outside the checkout.
    #[arg(long)]
    pub(super) out: PathBuf,
}

pub fn run(args: Vec<OsString>) -> Result<(), crate::CommandError> {
    let args = Args::parse_from(std::iter::once(OsString::from("build-aot-probe")).chain(args));
    super::gate_rom_recompile::field_probe::build(args).map_err(crate::CommandError::Message)
}
