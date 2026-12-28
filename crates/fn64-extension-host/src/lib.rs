//! Pure-Rust capability-scoped, metered WebAssembly extension validator and
//! deterministic interpreter (`fn64_v1` ABI).
//!
//! This crate owns zero dependency on `fn64-abi`, `fn64-runtime`,
//! `fn64-session`, or `fn64-shell`. All inputs and outputs cross as owned
//! scalar values. Default builds of `fn64-shell` do not depend on this crate.

pub mod admission;
pub mod engine;

#[cfg(test)]
mod tests;

pub use admission::{validate_module_bytes, AdmissionError, AdmittedModuleInfo};
pub use engine::{
    CompiledExtension, EffectAction, EffectSpec, EmittedEffect, EventInput, EventKind, EventOutput,
    ExtensionFault, ExtensionFaultCode, ExtensionGrants, HostValueWidth,
};

/// Exact runtime implementation version bound into `fn64.extension.v1` (`E`).
pub const RUNTIME_VERSION: &str = "wasmi-2.0.6";

/// Extension host policy version bound into `fn64.extension.v1` (`E`).
pub const POLICY_VERSION: u32 = 1;

/// Closed extension ABI token declared in `fn64.mod-profile.v2`.
pub const EXTENSION_ABI_V1: &str = "fn64.ext.v1";

/// Required WASM import module name.
pub const IMPORT_MODULE: &str = "fn64_v1";

/// Sole required WASM function export name.
pub const ENTRY_EXPORT: &str = "on_event";

/// Maximum accepted WASM module binary size (256 KiB).
pub const MAX_MODULE_BYTES: usize = 256 * 1024;

/// Maximum total function count including imports.
pub const MAX_FUNCTIONS: usize = 128;

/// Maximum declared type count.
pub const MAX_TYPES: usize = 64;

/// Maximum parameters per internal function.
pub const MAX_PARAMS_PER_FUNCTION: usize = 16;

/// Maximum locals per function.
pub const MAX_LOCALS_PER_FUNCTION: usize = 256;

/// Maximum nested control constructs (`block`/`loop`/`if`) per function.
pub const MAX_CONTROL_NESTING: usize = 64;

/// Maximum decoded operators across the entire module.
pub const MAX_TOTAL_OPERATORS: usize = 32_768;

/// Maximum private linear memory pages (fixed 64 KiB page, `min = max = 1`).
pub const MAX_MEMORY_PAGES: u64 = 1;

/// Fixed private linear memory size in bytes (64 KiB).
pub const MAX_MEMORY_BYTES: usize = 64 * 1024;

/// Maximum aggregate active data segment payload bytes (64 KiB).
pub const MAX_ACTIVE_DATA_BYTES: usize = 64 * 1024;

/// Maximum call frame recursion depth.
pub const MAX_CALL_FRAMES: usize = 64;

/// Maximum interpreter value stack height in bytes (64 KiB).
pub const MAX_VALUE_STACK_BYTES: usize = 64 * 1024;

/// Deterministic fuel budget reset before every `on_event` invocation.
pub const FUEL_PER_EVENT: u64 = 50_000;

/// Maximum total host function calls permitted in one `on_event` invocation.
pub const MAX_HOST_CALLS_PER_EVENT: u32 = 128;

/// Maximum `put` host calls permitted in one `on_event` invocation.
pub const MAX_PUT_CALLS_PER_EVENT: u32 = 64;

/// Number of persistent private 32-bit state words (256 bytes).
pub const STATE_WORDS: usize = 64;

/// Maximum granted cells per extension.
pub const MAX_CELLS: usize = 64;

/// Maximum granted effects per extension.
pub const MAX_EFFECTS: usize = 16;

/// Maximum poll events permitted between VI boundaries (including before first VI).
pub const MAX_POLLS_PER_VI: u8 = 64;
