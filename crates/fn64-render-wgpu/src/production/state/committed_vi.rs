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
use crate::targets::rdp_raster::gpu::GpuRdpRasterBackend;
use crate::targets::rdp_raster::SurfaceGeneration;
use crate::targets::{ColorCoverageState, ColorTargetKey, RdramHiddenCoverage};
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

enum CommittedDeferredSurface {
    GpuBuffer {
        buffer: wgpu::Buffer,
        #[allow(dead_code)]
        surface_generation: SurfaceGeneration,
    },
    /// Host-materialized merged target bytes whose guest RDRAM has not yet been
    /// synchronized (e.g., after a partial-rect CPU fallback onto a deferred
    /// target or after `set_dpc_readback_mode(MaterializeHostDigest)`).
    HostPendingRdramSync {
        logical_bytes: Arc<Vec<u8>>,
        coverage: Arc<ColorCoverageState>,
    },
}

pub(in crate::production) struct CommittedViState {
    delivery: PresentedFieldDelivery,
    dpc_readback_mode: DpcReadbackMode,
    pub(in crate::production) geometry: CommittedGeometry,
    hidden_coverage: Option<Arc<RdramHiddenCoverage>>,
    scanout_cache: crate::vi_scanout::ViScanoutCache,
    scanout_pass: crate::vi_scanout::CpuViScanoutPass,
    gpu_device_queue: Option<(wgpu::Device, wgpu::Queue, crate::GpuDeviceToken)>,
    gpu_vi_scanout: Option<GpuViScanoutPass>,
    deferred_targets: HashMap<ColorTargetKey, CommittedDeferredSurface>,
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
    }

    pub(in crate::production) fn set_hidden_coverage(&mut self, hidden: Arc<RdramHiddenCoverage>) {
        self.hidden_coverage = Some(hidden);
    }

    /// Install a loaded state's hidden bits. `None` is a console that has not
    /// drawn yet.
    pub(in crate::production) fn replace_hidden_coverage(
        &mut self,
        hidden: Option<Arc<RdramHiddenCoverage>>,
    ) {
        self.hidden_coverage = hidden;
    }

    pub(in crate::production) fn prewarm_gpu_vi_scanout(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        device_token: crate::GpuDeviceToken,
    ) {
        let same_device = matches!(
            &self.gpu_device_queue,
            Some((existing, _, existing_token))
                if existing == device && *existing_token == device_token
        );
        if !same_device {
            self.gpu_vi_scanout = None;
            self.gpu_device_queue = Some((device.clone(), queue.clone(), device_token));
        }
        let _ = self.gpu_vi_scanout.get_or_insert_with(|| {
            GpuViScanoutPass::new_with_token(device.clone(), device_token, queue.clone())
        });
    }

    pub(in crate::production) fn publish_gpu_color_target(
        &mut self,
        key: ColorTargetKey,
        buffer: wgpu::Buffer,
        surface_generation: SurfaceGeneration,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        device_token: crate::GpuDeviceToken,
    ) {
        match &self.gpu_device_queue {
            Some((existing, _, existing_token))
                if existing == device && *existing_token == device_token => {}
            _ => {
                // Device was recreated: discard any scanout pass bound to the old device.
                self.gpu_vi_scanout = None;
                self.gpu_device_queue = Some((device.clone(), queue.clone(), device_token));
            }
        }
        self.deferred_targets.retain(|existing_key, _| {
            *existing_key == key
                || !crate::targets::physical_ranges_overlap(existing_key.range(), key.range())
        });
        self.deferred_targets.insert(
            key,
            CommittedDeferredSurface::GpuBuffer {
                buffer,
                surface_generation,
            },
        );
    }

    /// Replaces any deferred GPU entry for `key` with host-materialized bytes
    /// whose guest RDRAM has not yet been flushed, so VI scanout never reads
    /// stale RDRAM even after a partial-rect CPU fallback or mode switch.
    pub(in crate::production) fn publish_host_pending_rdram_sync(
        &mut self,
        key: ColorTargetKey,
        logical_bytes: Vec<u8>,
        coverage: ColorCoverageState,
    ) {
        self.deferred_targets.retain(|existing_key, _| {
            *existing_key == key
                || !crate::targets::physical_ranges_overlap(existing_key.range(), key.range())
        });
        self.deferred_targets.insert(
            key,
            CommittedDeferredSurface::HostPendingRdramSync {
                logical_bytes: Arc::new(logical_bytes),
                coverage: Arc::new(coverage),
            },
        );
    }

    pub(in crate::production) fn invalidate_gpu_color_overlapping(&mut self, range: PhysicalRange) {
        self.deferred_targets.retain(|existing_key, _| {
            !crate::targets::physical_ranges_overlap(existing_key.range(), range)
        });
        self.geometry.invalidate_hle_overlapping(range);
        self.geometry.invalidate_hle_widescreen_overlapping(range);
    }

    /// Used exclusively inside HLE's own atomic commit loop: evicts overlapping
    /// raw-DPC deferred GPU surfaces WITHOUT tripping the external raw-write
    /// invalidation latch on HLE provenance (which `publish_hle_pass` manages
    /// directly in the same commit).
    pub(in crate::production) fn invalidate_gpu_color_overlapping_for_hle_commit(
        &mut self,
        range: PhysicalRange,
    ) {
        self.deferred_targets.retain(|existing_key, _| {
            !crate::targets::physical_ranges_overlap(existing_key.range(), range)
        });
    }

    pub(in crate::production) fn clear_gpu_color_targets(&mut self) {
        self.deferred_targets.clear();
        self.gpu_device_queue = None;
        self.gpu_vi_scanout = None;
        self.geometry.clear_hle_provenance();
        self.geometry.clear_hle_widescreen();
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(in crate::production) fn gpu_vi_sync_wait_total(&self) -> u64 {
        self.gpu_vi_scanout
            .as_ref()
            .map_or(0, GpuViScanoutPass::sync_wait_total)
    }

    /// Builds a patched copy of guest RDRAM (and hidden coverage) whenever one
    /// or more committed deferred targets overlap the VI scanout footprint and
    /// could not be scanned directly on GPU (for example, full-height VI AA
    /// reading one extra border row past `target_key`, multi-target spans,
    /// format mismatches, or host-materialized targets awaiting RDRAM sync).
    ///
    /// Returns `Ok(None)` with 0 allocations and 0 GPU waits when no deferred
    /// target overlaps the VI scanout footprint.
    fn materialize_overlapping_deferred_rdram(
        &self,
        vi: fn64_render::ViPresentation,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
    ) -> Result<Option<(Vec<u8>, Option<Arc<RdramHiddenCoverage>>)>, RenderError> {
        if self.deferred_targets.is_empty() || vi.source_blanked() {
            return Ok(None);
        }
        let footprint: Option<PhysicalRange> = vi
            .scanout
            .registers()
            .and_then(|registers| CpuFramebufferSlice::validate(vi, registers, memory, None).ok())
            .flatten()
            .and_then(|(slice, _)| {
                let start = slice.origin.byte_offset();
                let byte_len = u32::try_from(slice.source_dimensions.pixel_count())
                    .ok()?
                    .checked_mul(u32::from(slice.format.bytes_per_pixel()))?;
                let end = start.checked_add(byte_len)?;
                PhysicalRange::try_new(start, end).ok()
            });
        let overlapping: Vec<ColorTargetKey> = self
            .deferred_targets
            .keys()
            .copied()
            .filter(|key| {
                footprint.is_none_or(|fp| {
                    crate::targets::physical_ranges_overlap(key.range(), fp)
                })
            })
            .collect();
        if overlapping.is_empty() {
            return Ok(None);
        }

        #[cfg(feature = "field-costs")]
        let _cost =
            fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::Fallback);
        let mut patched = Vec::new();
        memory.copy_storage_range(0, memory.len(), &mut patched);
        let mut hidden_opt = self.hidden_coverage.as_ref().map(|h| (**h).clone());
        {
            let mut rdram_mut = fn64_runtime::RdramViewMut::from_storage(&mut patched);
            for key in overlapping {
                let surface = self
                    .deferred_targets
                    .get(&key)
                    .expect("overlapping key exists in deferred_targets");
                match surface {
                    CommittedDeferredSurface::GpuBuffer { buffer, .. } => {
                        let (device, queue, _) =
                            self.gpu_device_queue.as_ref().ok_or_else(|| {
                                RenderError::Backend {
                                    backend: "render-wgpu-vi-scanout",
                                    reason: "committed GPU color target missing device/queue for VI fallback readback".to_string(),
                                }
                            })?;
                        let (bytes, coverage) = GpuRdpRasterBackend::readback_color_cov_buffer(
                            device, queue, key, buffer,
                        )
                        .map_err(|err| RenderError::Backend {
                            backend: "render-wgpu-vi-scanout",
                            reason: format!("VI fallback GPU readback failed: {err}"),
                        })?;
                        rdram_mut.write_logical_bytes(
                            fn64_runtime::RdramAddr::from_offset(key.address().get()),
                            &bytes,
                        );
                        if let Some(hidden) = hidden_opt.as_mut() {
                            let _ = hidden.try_apply_direct(key, &bytes, &coverage);
                        }
                    }
                    CommittedDeferredSurface::HostPendingRdramSync {
                        logical_bytes,
                        coverage,
                    } => {
                        rdram_mut.write_logical_bytes(
                            fn64_runtime::RdramAddr::from_offset(key.address().get()),
                            logical_bytes,
                        );
                        if let Some(hidden) = hidden_opt.as_mut() {
                            let _ = hidden.try_apply_direct(key, logical_bytes, coverage);
                        }
                    }
                }
            }
        }
        Ok(Some((patched, hidden_opt.map(Arc::new))))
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
            || self.deferred_targets.is_empty()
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
            .deferred_targets
            .iter()
            .find_map(|(&key, surface)| match surface {
                CommittedDeferredSurface::GpuBuffer { buffer, .. } => {
                    GpuFramebufferHandle::from_rdp_color_cov_buffer(
                        buffer,
                        key,
                        slice.origin,
                        slice.source_dimensions,
                        slice.format,
                    )
                    .ok()
                    .map(|_| key)
                }
                CommittedDeferredSurface::HostPendingRdramSync { .. } => None,
            });
        let Some(matched_key) = matched else {
            return Ok(None);
        };
        let visible = self
            .geometry
            .vi_edge_blanking()
            .then(|| crate::vi_scanout::visible_columns(registers));
        let Some((device, queue, device_token)) = self.gpu_device_queue.as_ref() else {
            return Ok(None);
        };
        let pass = self.gpu_vi_scanout.get_or_insert_with(|| {
            GpuViScanoutPass::new_with_token(device.clone(), *device_token, queue.clone())
        });
        let CommittedDeferredSurface::GpuBuffer { buffer, .. } = self
            .deferred_targets
            .get(&matched_key)
            .expect("matched key exists in deferred_targets")
        else {
            unreachable!("matched key verified GpuBuffer above");
        };
        let handle = GpuFramebufferHandle::from_rdp_color_cov_buffer(
            buffer,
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
        let (resident_image, _receipt) =
            pass.scan_out_visible_to_resident_image(request, visible)?;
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
            || self.deferred_targets.is_empty()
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
            .deferred_targets
            .iter()
            .find_map(|(&key, surface)| match surface {
                CommittedDeferredSurface::GpuBuffer { buffer, .. } => {
                    GpuFramebufferHandle::from_rdp_color_cov_buffer(
                        buffer,
                        key,
                        slice.origin,
                        slice.source_dimensions,
                        slice.format,
                    )
                    .ok()
                    .map(|_| key)
                }
                CommittedDeferredSurface::HostPendingRdramSync { .. } => None,
            });
        let Some(matched_key) = matched else {
            return Ok(None);
        };
        let Some((device, queue, device_token)) = self.gpu_device_queue.as_ref() else {
            return Ok(None);
        };
        let pass = self.gpu_vi_scanout.get_or_insert_with(|| {
            GpuViScanoutPass::new_with_token(device.clone(), *device_token, queue.clone())
        });
        let CommittedDeferredSurface::GpuBuffer { buffer, .. } = self
            .deferred_targets
            .get(&matched_key)
            .expect("matched key exists in deferred_targets")
        else {
            unreachable!("matched key verified GpuBuffer above");
        };
        let handle = GpuFramebufferHandle::from_rdp_color_cov_buffer(
            buffer,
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
            PresentedFieldDelivery::Source => {
                let _ = self.geometry.advance_vi_retrace();
                if let Some((patched, _)) =
                    self.materialize_overlapping_deferred_rdram(vi, &memory)?
                {
                    let patched_mem = fn64_runtime::PhysicalRdramRead::from_storage(&patched);
                    ScannedField::Source(crate::vi_scanout::scan_out_rgba5551_source_field(
                        vi,
                        &patched_mem,
                    )?)
                } else {
                    ScannedField::Source(crate::vi_scanout::scan_out_rgba5551_source_field(
                        vi, &memory,
                    )?)
                }
            }
            PresentedFieldDelivery::PostVi => {
                let deblur = ViDeblurMode::from_flag(self.geometry.vi_deblur());
                if let Some(mut post_vi) = self.try_scan_out_gpu_post_vi(vi, &memory, deblur)? {
                    if let Some(status) = self.geometry.offer_field(&post_vi, &memory) {
                        post_vi.set_presentation_geometry(Err(status));
                    }
                    ScannedField::PostVi(post_vi)
                } else if let Some((patched, patched_hidden)) =
                    self.materialize_overlapping_deferred_rdram(vi, &memory)?
                {
                    let patched_mem = fn64_runtime::PhysicalRdramRead::from_storage(&patched);
                    let mut field = crate::vi_scanout::scan_out_guest_rdram_cached_with_pass(
                        &mut self.scanout_pass,
                        vi,
                        &patched_mem,
                        patched_hidden.as_ref(),
                        &mut self.scanout_cache,
                        deblur,
                    )?;
                    if self.geometry.vi_edge_blanking() {
                        crate::vi_scanout::blank_guard_bands(&mut field);
                    }
                    let mut post_vi = fn64_render::PresentedPostViField::rgba8888(
                        field.presentation,
                        field.width,
                        field.height,
                        field.rgba8,
                    )?;
                    if let Some(status) = self.geometry.offer_field(&post_vi, &patched_mem) {
                        post_vi.set_presentation_geometry(Err(status));
                    }
                    ScannedField::PostVi(post_vi)
                } else {
                    let mut field = crate::vi_scanout::scan_out_guest_rdram_cached_with_pass(
                        &mut self.scanout_pass,
                        vi,
                        &memory,
                        self.hidden_coverage.as_ref(),
                        &mut self.scanout_cache,
                        deblur,
                    )?;
                    if self.geometry.vi_edge_blanking() {
                        crate::vi_scanout::blank_guard_bands(&mut field);
                    }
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
                } else if let Some((patched, patched_hidden)) =
                    self.materialize_overlapping_deferred_rdram(vi, &memory)?
                {
                    let patched_mem = fn64_runtime::PhysicalRdramRead::from_storage(&patched);
                    ScannedField::Concrete(crate::vi_scanout::scan_out_guest_rdram_cached_with_pass(
                        &mut self.scanout_pass,
                        vi,
                        &patched_mem,
                        patched_hidden.as_ref(),
                        &mut self.scanout_cache,
                        ViDeblurMode::Reference,
                    )?)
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
            deferred_targets: HashMap::new(),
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
