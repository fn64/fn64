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

pub(super) const FORMAT: u32 = 1;

pub(super) struct SavedRenderer {
    format: u32,
    registers: RdpRegisters,
    tmem: SavedPhysicalTmem,
    memory: Option<SavedRdpMemory>,
}
fn64_runtime::state_struct!(SavedRenderer { format, registers, tmem, memory });

/// The whole encoding of the renderer's part, for the save format to pin.
#[doc(hidden)]
pub fn renderer_state_shape() -> String {
    fn64_runtime::state_codec::state_shape::<SavedRenderer>()
}

fn refusal(reason: impl Into<String>) -> RenderError {
    RenderError::Backend { backend: "render-wgpu/save-state", reason: reason.into() }
}

pub(super) fn decode(bytes: &[u8]) -> Result<SavedRenderer, RenderError> {
    let saved: SavedRenderer = decode_state(bytes).map_err(|error| refusal(error.to_string()))?;
    if saved.format != FORMAT {
        return Err(refusal(format!("renderer state format {} is not {FORMAT}", saved.format)));
    }
    Ok(saved)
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
        let SavedRenderer { format: _, registers, tmem, memory } = decode(bytes)?;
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

    pub(super) fn save_coherence_snapshot_inner(
        &self,
    ) -> fn64_render::RendererSaveCoherenceSnapshot {
        let (rdp_dirty_color_keys, rdp_dirty_z_keys) = self
            .rdp_raster_session
            .as_ref()
            .map_or((0, 0), |s| (s.all_dirty_color_keys().len(), s.all_dirty_z_keys().len()));
        let (hle_dirty_color_keys, hle_dirty_z_keys) = self
            .hle_raster_session
            .as_ref()
            .map_or((0, 0), |s| (s.all_dirty_color_keys().len(), s.all_dirty_z_keys().len()));
        fn64_render::RendererSaveCoherenceSnapshot {
            unpublished_completion: self.coordinator.has_unpublished_completion(),
            pending_raw_dpc_task_batch: self.pending_raw_dpc_task_batch.is_some(),
            pending_fill_publication: self.pending_fill_publication.is_some()
                || !self.task_batch_pending_fill_publications.is_empty(),
            stale_color_targets: self.rdram_stale_color_targets.len(),
            stale_z_buffers: self.rdram_stale_z_buffers.len(),
            rdp_dirty_color_keys,
            rdp_dirty_z_keys,
            hle_dirty_color_keys,
            hle_dirty_z_keys,
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ImageFormat;
    use fn64_render::ReservedImageFormat;
    use fn64_runtime::state_codec::StateDecodeError;

    #[test]
    fn image_save_tags_are_single_bytes_and_reject_high_bits() {
        use ImageFormat::*;
        for (tag, format) in [
            (0, Rgba),
            (1, Yuv),
            (2, ColorIndex),
            (3, IntensityAlpha),
            (4, Intensity),
            (5, Reserved(ReservedImageFormat::Format5)),
            (6, Reserved(ReservedImageFormat::Format6)),
            (7, Reserved(ReservedImageFormat::Format7)),
        ] {
            assert_eq!(encode_state(&format), [tag]);
            assert_eq!(decode_state::<ImageFormat>(&[tag]), Ok(format));
        }
        for tag in 8..=u8::MAX {
            assert_eq!(
                decode_state::<ImageFormat>(&[tag]),
                Err(StateDecodeError::InvalidValue {
                    what: "ImageFormat",
                    value: u64::from(tag),
                })
            );
        }
    }

    #[test]
    fn image_save_reserved_texture_survives_renderer_restore() {
        use crate::tmem::TextureImage;
        use fn64_render_ir::{PhysicalAddress, PhysicalMemoryLayout};

        let (mut source, _source_session) = WgpuBackend::try_new().unwrap();
        let image = TextureImage::from_wire(
            ImageFormat::Reserved(ReservedImageFormat::Format6),
            crate::PixelSize::Bits16,
            16,
            PhysicalAddress::try_new(0x200).unwrap(),
            PhysicalMemoryLayout::try_new(0x800000).unwrap(),
        );
        source.rdp_state.tmem_mut().set_texture_image(image);
        let mut ram = vec![0; 0x800000];
        let saved = source.save_renderer(&mut ram).unwrap();
        let (mut restored, _restored_session) = WgpuBackend::try_new().unwrap();
        restored.load_renderer(&saved).unwrap();
        assert_eq!(restored.rdp_state.tmem().texture_image(), Some(image));
        assert_eq!(restored.save_renderer(&mut ram).unwrap(), saved);
    }
}
