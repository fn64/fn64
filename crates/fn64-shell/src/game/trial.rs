//! The first fields of a game without a window, for [`crate::aot_trial`].

use super::{prepare_clean_exit, ControllerPortMask, PadLatch, RumbleLatch, Shell};
use crate::aot_trial::{Progress, TrialObserver, FIELDS, REPORT_EVERY};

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
    let (mut flat, mut compiled) = (true, 0);
    let mut observer = TrialObserver::default();
    for fields in (REPORT_EVERY..=fields).step_by(REPORT_EVERY as usize) {
        // What ran, not what is installed.
        let ((), ran) = fn64_cpu_runtime::measure_cpu_run(|| {
            for _ in 0..REPORT_EVERY {
                shell.pump_one_frame();
                // As for the window, so a crash in the picture path counts too.
                if shell.prepare_frame().is_some() {
                    flat &= shell.picture_is_flat();
                }
            }
        });
        compiled += ran.counts().verified_aot_entries;
        let progress = Progress {
            fields,
            flat,
            compiled,
        };
        println!("{}", progress.line());
        if observer.observe(progress) {
            break;
        }
    }
    prepare_clean_exit(&mut shell, "trial-start", &mut abi);
}
