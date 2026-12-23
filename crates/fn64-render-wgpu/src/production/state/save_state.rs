//! The renderer's part of a save state.
//!
//! Guest RDRAM is the framebuffer, so a save first writes every GPU-resident
//! target back. What remains is the RDP's registers, TMEM, and the hidden
//! coverage and depth bits RDRAM bytes cannot express.

use super::*;
use crate::state::save_codec::RdpRegisters;
use crate::targets::SavedRdpMemory;
use crate::tmem::SavedPhysicalTmem;
use fn64_runtime::state_codec::{decode_state, encode_state};

const FORMAT: u32 = 1;

struct SavedRenderer {
    format: u32,
    registers: RdpRegisters,
    tmem: SavedPhysicalTmem,
    memory: Option<SavedRdpMemory>,
}
fn64_runtime::state_struct!(SavedRenderer { format, registers, tmem, memory });

fn refusal(reason: impl Into<String>) -> RenderError {
    RenderError::Backend { backend: "render-wgpu/save-state", reason: reason.into() }
}

impl WgpuBackend {
    pub(super) fn save_renderer(&mut self, rdram: &mut [u8]) -> Result<Vec<u8>, RenderError> {
        self.require_idle_for_save()?;
        self.sync_all_gpu_resident_to_rdram(rdram)?;
        Ok(encode_state(&SavedRenderer {
            format: FORMAT,
            registers: RdpRegisters::capture(&self.rdp_state),
            tmem: self.coordinator.physical().save_state(),
            memory: self.color_targets.as_ref().map(ColorTargetRegistry::save_rdp_memory),
        }))
    }

    pub(super) fn load_renderer(&mut self, bytes: &[u8]) -> Result<(), RenderError> {
        self.require_idle_for_save()?;
        let SavedRenderer { format, registers, tmem, memory } =
            decode_state(bytes).map_err(|error| refusal(error.to_string()))?;
        if format != FORMAT {
            return Err(refusal(format!("renderer state format {format} is not {FORMAT}")));
        }
        registers.apply(&mut self.rdp_state);
        self.coordinator.mutate_active_physical(|physical| physical.load_state(tmem));
        self.raw_dpc_carry_in_before_last_plan = None;
        self.rdram_stale_color_targets.clear();
        self.rdram_stale_z_buffers.clear();
        // The sessions keep their compiled pipelines; only contents go.
        let everything = fn64_render_ir::PhysicalRange::try_new(
            0,
            fn64_render_ir::RDP_PHYSICAL_ADDRESS_BYTES,
        )
        .expect("the RDP address space is a valid range");
        for session in [&mut self.rdp_raster_session, &mut self.hle_raster_session] {
            if let Some(session) = session {
                session.invalidate_overlapping_range(everything);
            }
        }
        self.last_published_visual_target = None;
        // Geometry histories describe the abandoned timeline's targets.
        self.geometry.control().bump_generation();
        let live = self.color_targets.take();
        self.color_targets = memory.map(|memory| {
            let mut registry = live.unwrap_or_else(|| {
                ColorTargetRegistry::try_new(memory.layout(), COLOR_TARGET_REGISTRY_CAPACITY)
                    .expect("COLOR_TARGET_REGISTRY_CAPACITY is nonzero")
            });
            registry.load_rdp_memory(memory);
            registry
        });
        let mut committed = self.committed_vi.lock();
        committed.invalidate_gpu_color_overlapping(everything);
        committed.replace_hidden_coverage(
            self.color_targets.as_ref().map(ColorTargetRegistry::hidden_coverage),
        );
        Ok(())
    }

    fn require_idle_for_save(&self) -> Result<(), RenderError> {
        if self.coordinator.has_unpublished_completion()
            || self.pending_raw_dpc_task_batch.is_some()
            || self.pending_fill_publication.is_some()
            || !self.task_batch_pending_fill_publications.is_empty()
        {
            return Err(refusal("an RDP submission is not published yet"));
        }
        Ok(())
    }
}
