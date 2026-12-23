//! The suspended phase's part of a save state.

use super::*;

/// A suspended RSP phase as a save state carries it. The guest-task
/// observation is host telemetry about the original dispatch and is dropped.
pub(crate) struct SavedPollingTask {
    owner: RspInterpreterOwner,
    audio_task: bool,
    wait: RspWait,
    registers: fn64_audio::rsp::runtime::RspSavedRegisters,
    recognize_graphics_microcode: bool,
    initial_recognized_family: Option<Option<fn64_render::UcodeId>>,
    data: Option<TaskMicrocodeDataIdentity>,
    family: Option<fn64_render::UcodeId>,
    steps: u64,
    initial_imem: [u8; 4096],
    initial_generation: u64,
    replacements: Vec<PendingImemReplacement>,
    next_poll: u64,
}
fn64_runtime::state_struct!(SavedPollingTask {
    owner,
    audio_task,
    wait,
    registers,
    recognize_graphics_microcode,
    initial_recognized_family,
    data,
    family,
    steps,
    initial_imem,
    initial_generation,
    replacements,
    next_poll,
});

/// `Err` while the phase holds DPC submissions no file can carry.
pub(crate) fn save_lle_poll() -> Result<Option<SavedPollingTask>, ()> {
    POLLING.with_borrow(|pending| {
        let Some(task) = pending else { return Ok(None) };
        Ok(Some(SavedPollingTask {
            owner: task.owner,
            audio_task: task.audio_task,
            wait: task.wait,
            registers: task.state.architectural_state().save_registers().ok_or(())?,
            recognize_graphics_microcode: task.recognize_graphics_microcode,
            initial_recognized_family: task.initial_recognized_family,
            data: task.data,
            family: task.family,
            steps: task.steps,
            initial_imem: task.initial_imem,
            initial_generation: task.initial_generation,
            replacements: task.replacements.clone(),
            next_poll: task.next_poll,
        }))
    })
}

pub(crate) fn load_lle_poll(saved: Option<SavedPollingTask>) {
    use fn64_audio::rsp::runtime::{RspArchitecturalState, RspMachineState};
    let task = saved.map(|saved| {
        Box::new(PollingTask {
            owner: saved.owner,
            audio_task: saved.audio_task,
            wait: saved.wait,
            state: RspMachineState::from_architectural_state(
                RspArchitecturalState::from_saved_registers(saved.registers),
            ),
            recognize_graphics_microcode: saved.recognize_graphics_microcode,
            initial_recognized_family: saved.initial_recognized_family,
            data: saved.data,
            family: saved.family,
            observation: None,
            steps: saved.steps,
            initial_imem: saved.initial_imem,
            initial_generation: saved.initial_generation,
            replacements: saved.replacements,
            next_poll: saved.next_poll,
        })
    });
    POLLING.set(task);
}
