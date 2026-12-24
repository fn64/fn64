//! The first fields of a game without a window, for [`crate::aot_trial`].

use super::{prepare_clean_exit, ControllerPortMask, PadLatch, RumbleLatch, Shell};
use crate::aot_trial::{Progress, FIELDS, REPORT_EVERY};

pub(super) fn run(knobs: &crate::cli::Knobs) {
    play(knobs, FIELDS);
}

pub(super) fn play(knobs: &crate::cli::Knobs, fields: u32) {
    let (mut shell, mut abi) = Shell::boot(
        knobs,
        false,
        PadLatch::default(),
        ControllerPortMask::default(),
        RumbleLatch::default(),
    );
    let mut flat = true;
    for fields in 1..=fields {
        shell.pump_one_frame();
        // As for the window, so a crash in the picture path counts too.
        if shell.prepare_frame().is_some() {
            flat &= shell.picture_is_flat();
        }
        if fields % REPORT_EVERY == 0 {
            println!("{}", Progress { fields, flat }.line());
        }
    }
    prepare_clean_exit(&mut shell, "trial-start", &mut abi);
}
