//! Standalone, versioned save-state and in-game media wire format for fn64.
//!
//! This crate is a strict leaf crate: it depends on **no** other fn64 crate and
//! contains zero live runtime structs. Every type that reaches disk lives here.
//!
//! - Container format: [`CONTAINER_FORMAT`] (`1`, restricted ZIP `.fn64save`)
//! - Machine payload format: [`MACHINE_FORMAT`] (`26`, first released format `F26`)
//! - Released formats registry: [`RELEASED_FORMATS`] (empty until lock; once a
//!   format is added, its schema and fixtures never change)

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use flate2 as compression;

pub mod codec;
pub mod container;
pub mod legacy;
pub mod manifest;
pub mod migrate;
pub mod timing;
pub mod v26;

/// Current machine payload wire format version (Spec R4 §5.1).
pub const MACHINE_FORMAT: u32 = v26::FORMAT_VERSION;

/// Current `.fn64save` container format version (Spec R4 §5.1).
pub const CONTAINER_FORMAT: u32 = manifest::CONTAINER_FORMAT;

/// Released, permanently frozen machine formats (Spec R4 §5.1).
/// Starts empty until lock conditions are met; append-only thereafter.
pub const RELEASED_FORMATS: &[u32] = &[];

/// MIME type stored uncompressed as the first member of every `.fn64save` archive.
pub const MIMETYPE: &str = manifest::MIMETYPE;
