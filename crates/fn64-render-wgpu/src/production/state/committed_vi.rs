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
use crate::targets::RdramHiddenCoverage;
use fn64_render::{
    ConcurrentViPresentation, PresentedPostViFieldAvailability, PresentedSourceFieldAvailability,
    RenderError,
};
use std::sync::{Arc, Mutex, MutexGuard};

pub(in crate::production) struct CommittedViState {
    delivery: PresentedFieldDelivery,
    pub(in crate::production) geometry: CommittedGeometry,
    hidden_coverage: Option<Arc<RdramHiddenCoverage>>,
    scanout_cache: crate::vi_scanout::ViScanoutCache,
    scanout_pass: crate::vi_scanout::CpuViScanoutPass,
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

    pub(in crate::production) fn set_hidden_coverage(&mut self, hidden: Arc<RdramHiddenCoverage>) {
        self.hidden_coverage = Some(hidden);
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
                let deblur = crate::vi_scanout::ViDeblurMode::from_flag(self.geometry.vi_deblur());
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
            PresentedFieldDelivery::ConcreteDiagnostic => {
                // Diagnostic delivery always preserves reference VI filter
                // semantics; presentation-only VI de-blur applies only to live
                // PostVi presentation delivery.
                ScannedField::Concrete(crate::vi_scanout::scan_out_guest_rdram_cached_with_pass(
                    &mut self.scanout_pass,
                    vi,
                    &memory,
                    self.hidden_coverage.as_ref(),
                    &mut self.scanout_cache,
                    crate::vi_scanout::ViDeblurMode::Reference,
                )?)
            }
        })
    }
}

/// Shared handle: the backend keeps one, its concurrent presenter another.
#[derive(Clone)]
pub(in crate::production) struct CommittedVi(Arc<Mutex<CommittedViState>>);

impl CommittedVi {
    pub(in crate::production) fn new(geometry: CommittedGeometry) -> Self {
        Self(Arc::new(Mutex::new(CommittedViState {
            delivery: PresentedFieldDelivery::ConcreteDiagnostic,
            geometry,
            hidden_coverage: None,
            scanout_cache: crate::vi_scanout::ViScanoutCache::default(),
            scanout_pass: crate::vi_scanout::CpuViScanoutPass,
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
