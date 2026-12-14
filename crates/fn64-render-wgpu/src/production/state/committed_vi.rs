//! VI presentation state that a retrace may read while the backend itself is
//! executing a raw-DPC batch on the renderer worker.
//!
//! Interleaving closed here: the emulation thread presents field N from
//! guest RDRAM while the worker executes batch N+1. Only publication
//! (`publish_raw_dpc`), delivery selection, and presentation lock this state,
//! and all three run on the emulation thread; raw-DPC planning and execution
//! never reach it. A retrace therefore observes exactly the publications
//! that precede it in guest order, however far the worker has progressed,
//! and never waits on that worker.

use super::PresentedFieldDelivery;
use crate::production::presentation_geometry::CommittedGeometry;
use crate::targets::rdp_raster::SurfaceGeneration;
use crate::targets::{ColorTargetKey, RdramHiddenCoverage};
use crate::vi_scanout::gpu::GpuViScanoutPass;
use crate::vi_scanout::pass::{
    CpuFramebufferSlice, GpuFramebufferHandle, PresentTarget, ViDeblurMode, ViFilterConfig,
    ViScanoutPass, ViScanoutRequest, ViScanoutSource,
};
use crate::DpcReadbackMode;
use fn64_render::{
    ConcurrentViPresentation, PresentedPostViFieldAvailability, PresentedSourceFieldAvailability,
    RenderError,
};
use fn64_render_ir::PhysicalRange;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

struct CommittedGpuColorSurface {
    buffer: wgpu::Buffer,
    #[allow(dead_code)]
    surface_generation: SurfaceGeneration,
}

pub(in crate::production) struct CommittedViState {
    delivery: PresentedFieldDelivery,
    dpc_readback_mode: DpcReadbackMode,
    pub(in crate::production) geometry: CommittedGeometry,
    hidden_coverage: Option<Arc<RdramHiddenCoverage>>,
    scanout_cache: crate::vi_scanout::ViScanoutCache,
    scanout_pass: crate::vi_scanout::CpuViScanoutPass,
    gpu_device_queue: Option<(wgpu::Device, wgpu::Queue)>,
    gpu_vi_scanout: Option<GpuViScanoutPass>,
    gpu_committed_targets: HashMap<ColorTargetKey, CommittedGpuColorSurface>,
}

/// One retrace's output, before it is routed to the idle backend's
/// take-slots or returned from a concurrent presentation.
pub(in crate::production) enum ScannedField {
    Source(Option<fn64_render::PresentedSourceField>),
    PostVi(fn64_render::PresentedPostViField),
    Concrete(crate::PresentedField),
}

impl CommittedViState {
    pub(in crate::production) const fn delivery(&self) -> PresentedFieldDelivery {
        self.delivery
    }

    pub(in crate::production) fn select_delivery(&mut self, delivery: PresentedFieldDelivery) {
        self.delivery = delivery;
    }

    pub(in crate::production) fn set_dpc_readback_mode(&mut self, mode: DpcReadbackMode) {
        self.dpc_readback_mode = mode;
        if mode == DpcReadbackMode::MaterializeHostDigest {
            self.gpu_committed_targets.clear();
        }
    }

    pub(in crate::production) fn set_hidden_coverage(&mut self, hidden: Arc<RdramHiddenCoverage>) {
        self.hidden_coverage = Some(hidden);
    }

    pub(in crate::production) fn publish_gpu_color_target(
        &mut self,
        key: ColorTargetKey,
        buffer: wgpu::Buffer,
        surface_generation: SurfaceGeneration,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) {
        if self.gpu_device_queue.is_none() {
            self.gpu_device_queue = Some((device.clone(), queue.clone()));
        }
        self.gpu_committed_targets.retain(|existing_key, _| {
            *existing_key == key
                || !crate::targets::physical_ranges_overlap(existing_key.range(), key.range())
        });
        self.gpu_committed_targets.insert(
            key,
            CommittedGpuColorSurface {
                buffer,
                surface_generation,
            },
        );
    }

    pub(in crate::production) fn invalidate_gpu_color_overlapping(&mut self, range: PhysicalRange) {
        self.gpu_committed_targets.retain(|existing_key, _| {
            !crate::targets::physical_ranges_overlap(existing_key.range(), range)
        });
    }

    pub(in crate::production) fn clear_gpu_color_targets(&mut self) {
        self.gpu_committed_targets.clear();
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(in crate::production) fn gpu_vi_sync_wait_total(&self) -> u64 {
        self.gpu_vi_scanout
            .as_ref()
            .map_or(0, GpuViScanoutPass::sync_wait_total)
    }

    /// Attempts zero-readback GPU VI scanout directly from a committed
    /// `GpuRdpRasterSession::gpu_color_cov_buffer()` into a pooled GPU
    /// `Rgba8Unorm` texture (0 `device.poll(Wait)` stalls).
    fn try_scan_out_gpu_post_vi(
        &mut self,
        vi: fn64_render::ViPresentation,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
        deblur: ViDeblurMode,
    ) -> Result<Option<fn64_render::PresentedPostViField>, RenderError> {
        if self.dpc_readback_mode != DpcReadbackMode::DeferredGpuResident
            || self.gpu_committed_targets.is_empty()
        {
            return Ok(None);
        }
        let Some(registers) = vi.scanout.registers() else {
            return Ok(None);
        };
        let Some((slice, output_dimensions)) =
            CpuFramebufferSlice::validate(vi, registers, memory, None)?
        else {
            return Ok(None);
        };
        let filters = ViFilterConfig::from_presentation(vi, registers, slice.format, deblur)?;
        let matched = self
            .gpu_committed_targets
            .iter()
            .find_map(|(&key, surface)| {
                GpuFramebufferHandle::from_rdp_color_cov_buffer(
                    &surface.buffer,
                    key,
                    slice.origin,
                    slice.source_dimensions,
                    slice.format,
                )
                .ok()
                .map(|_| key)
            });
        let Some(matched_key) = matched else {
            return Ok(None);
        };
        let Some((device, queue)) = self.gpu_device_queue.as_ref() else {
            return Ok(None);
        };
        let pass = self
            .gpu_vi_scanout
            .get_or_insert_with(|| GpuViScanoutPass::new(device.clone(), queue.clone()));
        let surface = self
            .gpu_committed_targets
            .get(&matched_key)
            .expect("matched key exists in gpu_committed_targets");
        let handle = GpuFramebufferHandle::from_rdp_color_cov_buffer(
            &surface.buffer,
            matched_key,
            slice.origin,
            slice.source_dimensions,
            slice.format,
        )?;
        let request = ViScanoutRequest {
            source: ViScanoutSource::Gpu(handle),
            output_dimensions,
            filters,
        };
        let (resident_image, _receipt) = pass.scan_out_to_resident_image(request)?;
        let post_vi = fn64_render::PresentedPostViField::resident(
            vi,
            output_dimensions.width(),
            output_dimensions.height(),
            resident_image,
        )?;
        Ok(Some(post_vi))
    }

    /// Attempts GPU VI scanout into host RGBA8 bytes for `ConcreteDiagnostic`
    /// delivery when the target is GPU-resident under `DeferredGpuResident`.
    fn try_scan_out_gpu_concrete(
        &mut self,
        vi: fn64_render::ViPresentation,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
    ) -> Result<Option<crate::PresentedField>, RenderError> {
        if self.dpc_readback_mode != DpcReadbackMode::DeferredGpuResident
            || self.gpu_committed_targets.is_empty()
        {
            return Ok(None);
        }
        let Some(registers) = vi.scanout.registers() else {
            return Ok(None);
        };
        let Some((slice, output_dimensions)) =
            CpuFramebufferSlice::validate(vi, registers, memory, None)?
        else {
            return Ok(None);
        };
        let filters = ViFilterConfig::from_presentation(
            vi,
            registers,
            slice.format,
            ViDeblurMode::Reference,
        )?;
        let matched = self
            .gpu_committed_targets
            .iter()
            .find_map(|(&key, surface)| {
                GpuFramebufferHandle::from_rdp_color_cov_buffer(
                    &surface.buffer,
                    key,
                    slice.origin,
                    slice.source_dimensions,
                    slice.format,
                )
                .ok()
                .map(|_| key)
            });
        let Some(matched_key) = matched else {
            return Ok(None);
        };
        let Some((device, queue)) = self.gpu_device_queue.as_ref() else {
            return Ok(None);
        };
        let pass = self
            .gpu_vi_scanout
            .get_or_insert_with(|| GpuViScanoutPass::new(device.clone(), queue.clone()));
        let surface = self
            .gpu_committed_targets
            .get(&matched_key)
            .expect("matched key exists in gpu_committed_targets");
        let handle = GpuFramebufferHandle::from_rdp_color_cov_buffer(
            &surface.buffer,
            matched_key,
            slice.origin,
            slice.source_dimensions,
            slice.format,
        )?;
        let request = ViScanoutRequest {
            source: ViScanoutSource::Gpu(handle),
            output_dimensions,
            filters,
        };
        let mut rgba8 = Vec::new();
        let _ = pass.execute(request, PresentTarget::CpuRgba8(&mut rgba8))?;
        Ok(Some(crate::PresentedField {
            presentation: vi,
            width: output_dimensions.width(),
            height: output_dimensions.height(),
            rgba8,
        }))
    }

    /// The single VI scanout implementation behind both
    /// `WgpuBackend::present` and [`WgpuConcurrentViPresenter`].
    pub(in crate::production) fn scan_out(
        &mut self,
        request: fn64_render::PresentRequest<'_>,
    ) -> Result<ScannedField, RenderError> {
        let (vi, memory) = request.into_parts();
        let memory = match memory {
            fn64_render::PresentMemory::Physical(memory) => memory,
            fn64_render::PresentMemory::BackendResidentCompatibility => {
                return Err(RenderError::Backend {
                    backend: "render-wgpu",
                    reason: "PresentMemory::BackendResidentCompatibility is not supported: \
                             WgpuBackend retains no resident scanout image. Its color targets \
                             are published into guest RDRAM and its triangle_draw_output is one \
                             submission's readback, not a VI-sampled framebuffer. Use \
                             PresentRequest::live or PresentRequest::physical_compatibility, \
                             which supply the physical memory this backend scans out."
                        .to_string(),
                })
            }
        };
        Ok(match self.delivery {
            PresentedFieldDelivery::Source => ScannedField::Source(
                crate::vi_scanout::scan_out_rgba5551_source_field(vi, &memory)?,
            ),
            PresentedFieldDelivery::PostVi => {
                let deblur = ViDeblurMode::from_flag(self.geometry.vi_deblur());
                if let Some(mut post_vi) = self.try_scan_out_gpu_post_vi(vi, &memory, deblur)? {
                    if let Some(status) = self.geometry.offer_field(&post_vi, &memory) {
                        post_vi.set_presentation_geometry(Err(status));
                    }
                    ScannedField::PostVi(post_vi)
                } else {
                    let field = crate::vi_scanout::scan_out_guest_rdram_cached_with_pass(
                        &mut self.scanout_pass,
                        vi,
                        &memory,
                        self.hidden_coverage.as_ref(),
                        &mut self.scanout_cache,
                        deblur,
                    )?;
                    let mut post_vi = fn64_render::PresentedPostViField::rgba8888(
                        field.presentation,
                        field.width,
                        field.height,
                        field.rgba8,
                    )?;
                    if let Some(status) = self.geometry.offer_field(&post_vi, &memory) {
                        post_vi.set_presentation_geometry(Err(status));
                    }
                    ScannedField::PostVi(post_vi)
                }
            }
            PresentedFieldDelivery::ConcreteDiagnostic => {
                if let Some(field) = self.try_scan_out_gpu_concrete(vi, &memory)? {
                    ScannedField::Concrete(field)
                } else {
                    // Diagnostic delivery always preserves reference VI filter
                    // semantics; presentation-only VI de-blur applies only to live
                    // PostVi presentation delivery.
                    ScannedField::Concrete(crate::vi_scanout::scan_out_guest_rdram_cached_with_pass(
                        &mut self.scanout_pass,
                        vi,
                        &memory,
                        self.hidden_coverage.as_ref(),
                        &mut self.scanout_cache,
                        ViDeblurMode::Reference,
                    )?)
                }
            }
        })
    }
}

/// Shared handle: the backend keeps one, its concurrent presenter another.
#[derive(Clone)]
pub(in crate::production) struct CommittedVi(Arc<Mutex<CommittedViState>>);

impl CommittedVi {
    pub(in crate::production) fn new(
        geometry: CommittedGeometry,
        dpc_readback_mode: DpcReadbackMode,
    ) -> Self {
        Self(Arc::new(Mutex::new(CommittedViState {
            delivery: PresentedFieldDelivery::ConcreteDiagnostic,
            dpc_readback_mode,
            geometry,
            hidden_coverage: None,
            scanout_cache: crate::vi_scanout::ViScanoutCache::default(),
            scanout_pass: crate::vi_scanout::CpuViScanoutPass,
            gpu_device_queue: None,
            gpu_vi_scanout: None,
            gpu_committed_targets: HashMap::new(),
        })))
    }

    pub(in crate::production) fn lock(&self) -> MutexGuard<'_, CommittedViState> {
        self.0
            .lock()
            .expect("committed VI presentation state poisoned by an earlier panic")
    }
}

pub(in crate::production) struct WgpuConcurrentViPresenter(pub(in crate::production) CommittedVi);

impl fn64_render::ConcurrentViPresenter for WgpuConcurrentViPresenter {
    /// The concrete diagnostic field lives on the backend (borrowed by
    /// `WgpuBackend::presented_field`), which the worker owns meanwhile, so
    /// that stage declines rather than scanning out a field nobody can read.
    fn present_concurrent(
        &self,
        request: fn64_render::PresentRequest<'_>,
    ) -> Result<ConcurrentViPresentation, RenderError> {
        let mut state = self.0.lock();
        if state.delivery() == PresentedFieldDelivery::ConcreteDiagnostic {
            return Ok(ConcurrentViPresentation::Declined);
        }
        Ok(match state.scan_out(request)? {
            ScannedField::Source(field) => ConcurrentViPresentation::Presented {
                source: field.map_or(
                    PresentedSourceFieldAvailability::Unsupported,
                    PresentedSourceFieldAvailability::Ready,
                ),
                post_vi: PresentedPostViFieldAvailability::Unsupported,
            },
            ScannedField::PostVi(field) => ConcurrentViPresentation::Presented {
                source: PresentedSourceFieldAvailability::Unsupported,
                post_vi: PresentedPostViFieldAvailability::Ready(field),
            },
            ScannedField::Concrete(_) => unreachable!("concrete delivery declined above"),
        })
    }
}
