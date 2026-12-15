use super::{prepare_clean_exit, ControllerPortMask, PadLatch, RumbleLatch, Shell, STEPS_PER_PUMP};
use crate::cli::{FieldReplayPaths, Knobs};
use fn64_boot_harness::field_replay::{delivery_hash, pump_to_vi, Deliveries, FieldScript};
use std::io;

pub(super) fn run(knobs: &Knobs, paths: &FieldReplayPaths) -> io::Result<()> {
    let script = FieldScript::load(&paths.input)?;
    let fields = script.fields();
    let file = std::fs::File::create_new(&paths.output)?;
    let (mut shell, mut abi) = Shell::boot(
        knobs,
        true,
        PadLatch::default(),
        ControllerPortMask::default(),
        RumbleLatch::default(),
    );
    let result = measure(&mut shell, script, fields);
    prepare_clean_exit(&mut shell, "field-replay", &mut abi);
    serde_json::to_writer(file, &result?).map_err(io::Error::other)
}

fn measure(shell: &mut Shell, script: FieldScript, fields: u64) -> io::Result<serde_json::Value> {
    if shell.active_renderer != "wgpu" {
        return Err(io::Error::other("field replay needs wgpu post-VI delivery"));
    }
    let mut replay = script.install();
    let mut deliveries = Deliveries::default();
    let mut hashes = Vec::new();
    let mut drain = fn64_boot_harness::GuestDrain::default();
    for number in 1..=fields {
        pump_to_vi(&mut drain, Some(&mut replay), |steps| {
            u64::from(steps) > STEPS_PER_PUMP
        })
        .ok_or_else(|| io::Error::other("field replay exceeded the shell pump step limit"))?;
        hashes.push(delivery_hash(deliveries.drain(number)));
    }
    let (gfx, audio) = fn64_abi::task_counts();
    Ok(serde_json::json!({
        "schema":"fn64.shell-field-replay.v1",
        "rom_sha256":shell.identity.id(),
        "field_replay_sha256":replay.input_sha256(),
        "field_cpu_ns":replay.cpu_ns(),
        "frame_hashes":hashes,
        "vi_fields":fields,
        "unsupported_presents":deliveries.unsupported,
        "unique_presents":deliveries.unique,
        "gfx_tasks":gfx,
        "audio_tasks":audio,
    }))
}
