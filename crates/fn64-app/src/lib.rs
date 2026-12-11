//! Platform-independent title selection and session transitions.
//!
//! [`TitleRegistry`] pairs each title with the host's launch handle.
//! [`LaunchPlan`] selects intake, direct launch or the library. Hosts
//! translate [`AppFlow`] transitions into session operations. The desktop
//! multi-title window and production switching loop are tracked in #439.

pub mod flow;
pub mod library;

pub use flow::{AppFlow, AppStage, AppTransition};
pub use library::{LaunchPlan, LibraryTitle, RegistryEntry, TitleRegistry};
