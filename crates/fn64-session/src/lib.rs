//! Runtime ROM sessions: boot any recognized cartridge image with no linked
//! title, through the dynamic-mapped runtime.
//!
//! The boot is three typed stages so an interactive host can wire its own
//! renderer, audio and save store between them:
//!
//! 1. [`PreparedRom::discover`] is pure: it normalizes the image, proves the
//!    IPL3 boot bank, and infers the device profile. It touches no ABI state,
//!    so a launcher can vet a dropped file before committing to it.
//! 2. [`PreparedRom::install`] configures this thread's ABI owners.
//! 3. [`InstalledRom::start`] imports the bootstrap image and creates thread 0.
//!
//! [`headless`] composes all three with a stock wgpu backend for the capture
//! and probe tools.
//!
//! This crate must not depend on `fn64-boot-harness`: the harness owns the
//! linked-title boot, and either crate may later need to sit above the other.

mod bindings;
mod boot_clock;
mod context;
mod discover;
pub mod headless;
mod start;

pub use discover::{DiscoverOptions, PreparedRom, SessionError};
pub use start::{configure_interactive_observation, GeneratedProgram, InstalledRom, StartOptions};

/// Length of the guest RDRAM allocation the ABI owns after
/// [`InstalledRom::start`]; host backends are registered against it.
pub const GUEST_RDRAM_LEN: usize = fn64_cpu_runtime::RDRAM_LEN;
