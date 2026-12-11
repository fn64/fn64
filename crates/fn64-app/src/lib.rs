//! `fn64-app`: the platform-agnostic multi-title app core.
//!
//! Stage 8b extracted this crate so one set of launch/orchestration decisions
//! serves every host: the winit desktop shell today, and the thin iOS/tvOS,
//! Android, and Web hosts Stage 8c adds. It owns the [`TitleRegistry`] of
//! launchable titles, the [`LaunchPlan`] policy (a standalone single-title
//! build launches directly; a multi-title build opens the Library UI first),
//! and the [`AppFlow`] state machine that drives a gamepad-navigable
//! Title A -> Library -> Title B switch.
//!
//! Deliberately dependency-free (std only): the registry is generic over the
//! host's launch handle, so nothing here names `fn64-abi`, `fn64-runtime`,
//! `fn64-render-*`, `fn64-audio`, `egui`, `winit`, or `gilrs`. Hosts map their
//! own title plugins onto [`RegistryEntry::handle`] and translate
//! [`AppTransition`]s into their session lifecycle.

pub mod flow;
pub mod library;

pub use flow::{AppFlow, AppStage, AppTransition};
pub use library::{LaunchPlan, LibraryTitle, RegistryEntry, TitleRegistry};