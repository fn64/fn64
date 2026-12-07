//! Per-title identity and replay-input types shared by ROM intake and the
//! boot harness.
//!
//! `fn64-runtime` is this crate's only workspace dependency, so ROM intake can
//! validate a title manifest without linking the ABI, render, or audio stacks
//! that `fn64-boot-harness` pulls in.

mod controller_input_schedule;
mod title_manifest;

pub use controller_input_schedule::{
    parse_controller_input_schedule, ControllerInputPhase, ControllerInputSchedule,
    ControllerInputScheduleError, CONTROLLER_INPUT_SCHEDULE_SCHEMA,
};
pub use fn64_runtime::TvType;
pub use title_manifest::{
    is_valid_sha256_hex, parse_save_chip, parse_tv_type, sha256_hex, AcceptedRomInput,
    CartridgeSaveChip, RomTransform, TitleManifest, TitleManifestError,
};
