//! The shared headless boot lives in `crates/fn64-session`; the corpus reel,
//! Stage D and the K10 probe all include this file.

#[allow(unused_imports)] // each including tool uses a different subset
pub use fn64_session::{
    headless::{
        boot, boot_rom, boot_with, boot_with_program, BootInfo, BootOptions, SaveOpener,
        SaveTypeChoice,
    },
    GeneratedProgram,
};
