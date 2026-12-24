//! Synthetic runners built by the real emitter for the ABI dispatcher tests.
#![allow(
    unused_variables,
    unused_imports,
    unused_mut,
    unused_labels,
    unused_parens,
    clippy::all
)]

use fn64_cpu_runtime::*;
pub mod random;
include!(concat!(env!("OUT_DIR"), "/runners.rs"));
