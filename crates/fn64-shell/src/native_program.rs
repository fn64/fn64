//! The native code this process was built with, if any.
//!
//! A game compiled by [`crate::aot_manager`] is this same shell plus one ROM's
//! generated resident bank, installed here before `main` runs. The rest of the
//! shell is identical, so a native build handed another ROM still boots it
//! through the dynamic runtime.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use fn64_session::GeneratedProgram;

struct NativeProgram {
    rom_digest: [u8; 32],
    build: fn() -> GeneratedProgram,
}

static INSTALLED: OnceLock<NativeProgram> = OnceLock::new();
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Names the ROM and defers building its program: the code bank is large and
/// belongs to the emulation thread.
#[allow(dead_code)] // Called by the generated driver through `play/Cargo.toml`.
pub fn install(rom_digest: [u8; 32], build: fn() -> GeneratedProgram) {
    if INSTALLED.set(NativeProgram { rom_digest, build }).is_err() {
        panic!("a process runs one native program");
    }
}

/// Lowercase hex SHA-256 of the ROM this process carries native code for.
pub fn installed() -> Option<String> {
    INSTALLED.get().map(|native| hex(&native.rom_digest))
}

/// Whether this process carries native code for the ROM with this lowercase
/// hex SHA-256.
pub fn covers(rom_sha256: &str) -> bool {
    installed().is_some_and(|installed| installed == rom_sha256)
}

/// The program to boot this ROM with; `None` boots it dynamically.
pub fn take_for(rom_sha256: &str) -> Option<GeneratedProgram> {
    let native = INSTALLED.get().filter(|_| covers(rom_sha256))?;
    RUNNING.store(true, Ordering::Relaxed);
    Some((native.build)())
}

/// Whether the booted game runs its native code.
pub fn running() -> bool {
    RUNNING.load(Ordering::Relaxed)
}

fn hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}
