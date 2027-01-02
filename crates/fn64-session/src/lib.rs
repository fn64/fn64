//! Runtime ROM sessions: boot any recognized cartridge image with no linked
//! title, through the dynamic-mapped runtime.
//!
//! The boot is three typed stages so an interactive host can wire its own
//! renderer, audio and save store between them:
//!
//! 1. [`PreparedRom::discover`] is pure: it normalizes the image, proves the
//!    IPL3 boot bank or finds the ELF executable an open IPL3 would load, and
//!    infers the device profile. It touches no ABI state,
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
mod elf_boot;
pub mod headless;
mod observed;
// Share the format sources with the leaf crate. The locked app graph has
// flate2 here and serde_json in the desktop host, so the host supplies the
// container codec to StateSlots while the session owns the machine mapping.
#[doc(hidden)]
pub use flate2 as compression;
#[path = "../../fn64-save-format/src/codec.rs"]
pub mod codec;
#[path = "../../fn64-save-format/src/migrate.rs"]
pub mod migrate;
#[path = "../../fn64-save-format/src/timing.rs"]
pub mod timing;
#[path = "../../fn64-save-format/src/v26.rs"]
pub mod v26;
pub const MACHINE_FORMAT: u32 = v26::FORMAT_VERSION;
pub mod save_convert;
pub mod save_states;
mod start;
#[cfg(test)]
mod synthetic_kernel;

pub use context::{default_entry_count, Cp0Handoff};
pub use discover::{
    DiscoverOptions, GeneratedProvenance, ModProfileProvenance, PreparedRom, SessionError,
};
pub use elf_boot::ElfBootError;
pub use fn64_rom_intake::PatchProvenance;
pub use observed::{
    disable_observed_code_recording, enable_observed_code_recording,
    flush_observed_code_to_store, ObservedFlushReport,
};
pub use start::{configure_interactive_observation, GeneratedProgram, InstalledRom, StartOptions};

/// Length of the guest RDRAM allocation the ABI owns after
/// [`InstalledRom::start`]; host backends are registered against it.
pub const GUEST_RDRAM_LEN: usize = fn64_cpu_runtime::RDRAM_LEN;

/// Run `body` as one whole session. Its ABI owners are thread-local, and the
/// executable write barrier serves one live session per process.
#[cfg(test)]
pub(crate) fn on_session_thread<T: Send + 'static>(
    body: impl FnOnce() -> T + Send + 'static,
) -> T {
    static ONE_SESSION: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ONE_SESSION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::thread::spawn(|| {
        let result = body();
        let _ = fn64_abi::teardown_and_reset_session();
        result
    })
    .join()
    .expect("session thread")
}
