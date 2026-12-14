//! Production-owned GPU-resident RDP raster session with lazy fence-guarded
//! RDRAM readback.
//!
//! Lazily initialized on [`crate::production::WgpuBackend`] on first seam use
//! whenever a GPU adapter is present. Keeps active color+coverage+depth surfaces
//! GPU-resident across back-to-back batches with **0** `device.poll(Wait)`
//! stalls on submit, materializing host bytes lazily only when a host/guest CPU
//! read or publication requires them.
//!
//! **Current integration scope:** this session is a production-owned seam on
//! `WgpuBackend`. Live `execute_raw_dpc` draw routing remains on the
//! authoritative CPU path until Z-image address keying (`SetZImage`, so two
//! color targets sharing one Z-buffer alias the same depth storage) is wired in
//! a follow-up slice.

use std::collections::HashMap;

use crate::targets::ColorTargetKey;

use super::gpu::GpuRdpRasterBackend;
use super::{
    ColorDepthSurfaceHandle, RdpDrawBatch, RdpRasterBackend, RdpRasterError, ReadbackFence,
    SurfaceReadback, SurfaceSeed,
};

/// Explicit host-synchronization state of a GPU-resident color+depth surface.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum GpuHostSyncState {
    /// Host bytes are up to date with the latest GPU generation (no readback needed).
    Clean,
    /// GPU has newer mutations authorized by [`ReadbackFence`] that have not yet
    /// been copied back to host memory.
    DirtyOnGpu(ReadbackFence),
}

struct GpuCachedTarget {
    handle: ColorDepthSurfaceHandle,
    sync_state: GpuHostSyncState,
}

/// Strongly-typed production session routing eligible RDP batches onto
/// [`GpuRdpRasterBackend`] with lazy fence-guarded host readback.
///
/// Surfaces are currently keyed by [`ColorTargetKey`] (1:1 color+depth
/// lifetime); sharing one depth buffer across multiple color targets requires
/// explicit `SetZImage` address keying before live `execute_raw_dpc` switchover.
pub(crate) struct GpuRdpRasterSession {
    backend: GpuRdpRasterBackend,
    targets: HashMap<ColorTargetKey, GpuCachedTarget>,
}

impl GpuRdpRasterSession {
    pub(crate) fn new(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        Self {
            backend: GpuRdpRasterBackend::new(device, queue),
            targets: HashMap::new(),
        }
    }

    /// Cumulative synchronous `device.poll(Wait)` count across this session.
    pub(crate) const fn sync_wait_total(&self) -> u64 {
        self.backend.sync_wait_total()
    }

    /// Current host-sync state for `key`, or `None` if no GPU surface exists yet.
    pub(crate) fn host_sync_state(&self, key: ColorTargetKey) -> Option<GpuHostSyncState> {
        self.targets.get(&key).map(|entry| entry.sync_state)
    }

    /// Evicts any cached GPU-resident surface for `key` (e.g. after a host/CPU
    /// write invalidates the GPU copy). The next `submit_batch` for `key` will
    /// re-seed from `seed_if_missing`.
    pub(crate) fn invalidate(&mut self, key: ColorTargetKey) -> bool {
        self.targets.remove(&key).is_some()
    }

    /// Submits one validated [`RdpDrawBatch`] to the GPU-resident surface for
    /// `batch.target_key()`, creating and seeding the surface on first touch.
    ///
    /// Performs **0** `device.poll(Wait)` stalls and marks the surface
    /// [`GpuHostSyncState::DirtyOnGpu`]. If `submit_batch` fails, the surface's
    /// prior sync state is preserved (and a newly created surface is not left
    /// behind).
    pub(crate) fn submit_batch(
        &mut self,
        seed_if_missing: SurfaceSeed<'_>,
        batch: &RdpDrawBatch,
    ) -> Result<ReadbackFence, RdpRasterError> {
        let key = batch.target_key();
        let created = !self.targets.contains_key(&key);
        if created {
            let handle = self.backend.create_surface(key, seed_if_missing)?;
            self.targets.insert(
                key,
                GpuCachedTarget {
                    handle,
                    sync_state: GpuHostSyncState::Clean,
                },
            );
        }
        let entry = self
            .targets
            .get_mut(&key)
            .expect("target inserted or already present");
        match self.backend.submit_batch(&mut entry.handle, batch) {
            Ok(fence) => {
                entry.sync_state = GpuHostSyncState::DirtyOnGpu(fence);
                Ok(fence)
            }
            Err(err) => {
                if created {
                    self.targets.remove(&key);
                }
                Err(err)
            }
        }
    }

    /// Lazily reads back host bytes, coverage, and depth for `key` if and only
    /// if the GPU surface is [`GpuHostSyncState::DirtyOnGpu`].
    ///
    /// Returns `Ok(None)` with **0** GPU polls when the surface is already
    /// [`GpuHostSyncState::Clean`] or absent. On readback failure (e.g. a
    /// sticky GPU TMEM/inter-cvg trap), the surface remains
    /// [`GpuHostSyncState::DirtyOnGpu`].
    pub(crate) fn materialize_lazy(
        &mut self,
        key: ColorTargetKey,
    ) -> Result<Option<SurfaceReadback>, RdpRasterError> {
        let Some(entry) = self.targets.get_mut(&key) else {
            return Ok(None);
        };
        let GpuHostSyncState::DirtyOnGpu(fence) = entry.sync_state else {
            return Ok(None);
        };
        let readback = self.backend.readback_surface(&entry.handle, fence)?;
        entry.sync_state = GpuHostSyncState::Clean;
        Ok(Some(readback))
    }

    /// Exposes the device-resident `u32`-packed color+coverage storage buffer
    /// for zero-readback consumption by downstream GPU passes (e.g. VI scanout).
    ///
    /// Returns `Ok(None)` if `key` has no resident surface, or `Err(..)` loudly
    /// if internal backend/handle lookup fails.
    pub(crate) fn gpu_color_cov_buffer(
        &self,
        key: ColorTargetKey,
    ) -> Result<Option<&wgpu::Buffer>, RdpRasterError> {
        let Some(entry) = self.targets.get(&key) else {
            return Ok(None);
        };
        self.backend.gpu_color_cov_buffer(&entry.handle).map(Some)
    }
}
