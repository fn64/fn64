//! Production-owned GPU-resident RDP raster session with strongly-typed
//! `SetZImage` (`ZBufferKey`) shared depth residency and lazy fence-guarded
//! RDRAM readback.
//!
//! Lazily initialized on [`crate::production::WgpuBackend`] whenever a GPU
//! adapter is present. Keeps active color+coverage surfaces (`ColorTargetKey`)
//! and `SetZImage` depth buffers (`ZBufferKey`) GPU-resident across back-to-back
//! batches with **0** `device.poll(Wait)` stalls on submit, materializing host
//! bytes lazily only when a host/guest CPU read or publication requires them.
//!
//! Both color and Z-buffer residency enforce atomic commit discipline: a
//! GPU-mutated surface is only reusable by a later live `execute_raw_dpc`
//! packet after `publish_raw_dpc` commits the exact [`SurfaceGeneration`] that
//! produced it. Eviction frees GPU buffers via `release_surface`/`release_z_buffer`.

use std::collections::HashMap;

use fn64_render_ir::PhysicalRange;

use crate::targets::{ColorTargetKey, TargetGeneration};

use super::gpu::GpuRdpRasterBackend;
use super::{
    BatchSubmitFences, ColorDepthSurfaceHandle, DepthSeed, RdpBatchDepthAttachment, RdpDrawBatch,
    RdpRasterBackend, RdpRasterError, ReadbackFence, SurfaceGeneration, SurfaceReadback,
    SurfaceSeed, ZBufferHandle, ZBufferKey, ZBufferReadback, ZBufferReadbackFence,
};

/// Explicit host-synchronization state of a GPU-resident color surface.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum GpuHostSyncState {
    /// Host bytes are up to date with the latest GPU generation (no readback needed).
    Clean,
    /// GPU has newer mutations authorized by [`ReadbackFence`] that have not yet
    /// been copied back to host memory.
    DirtyOnGpu(ReadbackFence),
}

/// Explicit host-synchronization state of a GPU-resident `SetZImage` depth surface.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum GpuZHostSyncState {
    /// Host depth cells are up to date with the latest GPU generation.
    Clean,
    /// GPU has newer depth mutations authorized by [`ZBufferReadbackFence`].
    DirtyOnGpu(ZBufferReadbackFence),
}

/// Strongly-typed depth attachment + lazy creation seed for
/// [`GpuRdpRasterSession::submit_batch`].
#[derive(Copy, Clone, Debug)]
pub(crate) enum DepthAttachmentSeed<'a> {
    /// Batch does not read or update any `SetZImage` depth buffer.
    None,
    /// Batch binds the shared `SetZImage` depth buffer identified by `key`,
    /// seeding it from `seed_if_missing` only if not already GPU-resident.
    Bound {
        key: ZBufferKey,
        seed_if_missing: DepthSeed<'a>,
    },
}

/// Typed commit token binding a GPU-executed packet's exact color and optional
/// depth [`SurfaceGeneration`]s to `publish_raw_dpc`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct GpuRdpCommitToken {
    pub(crate) updates_depth: bool,
    pub(crate) color_key: ColorTargetKey,
    pub(crate) color_surface_gen: SurfaceGeneration,
    pub(crate) z_commit: Option<(ZBufferKey, SurfaceGeneration)>,
}

struct GpuCachedColorTarget {
    handle: ColorDepthSurfaceHandle,
    sync_state: GpuHostSyncState,
    /// `(registry_generation, surface_generation)` pair committed by
    /// `publish_raw_dpc`. Cleared on every `submit_batch` so uncommitted or
    /// failed packets are never reused by subsequent live packets.
    committed: Option<(TargetGeneration, SurfaceGeneration)>,
    /// Last host readback for `handle.generation()`, cleared on `submit_batch`
    /// so a speculative task-batch materialization cannot strand a durable
    /// `GpuResidentDeferred` resident if the batch aborts before publish.
    cached_host: Option<SurfaceReadback>,
}

struct GpuCachedZBuffer {
    handle: ZBufferHandle,
    sync_state: GpuZHostSyncState,
    /// `SurfaceGeneration` committed by `publish_raw_dpc`. Cleared whenever
    /// `submit_batch` updates depth so failed/dropped packets never leak
    /// speculative Z into later live packets.
    committed_surface_gen: Option<SurfaceGeneration>,
    cached_host: Option<ZBufferReadback>,
}

impl GpuCachedZBuffer {
    fn is_undrawn_seed(&self) -> bool {
        matches!(self.sync_state, GpuZHostSyncState::Clean) && self.cached_host.is_none()
    }
}

/// Strongly-typed production session routing eligible RDP batches onto
/// [`GpuRdpRasterBackend`] with shared [`ZBufferKey`] depth residency and lazy
/// fence-guarded host readback.
pub(crate) struct GpuRdpRasterSession {
    backend: GpuRdpRasterBackend,
    color_targets: HashMap<ColorTargetKey, GpuCachedColorTarget>,
    z_buffers: HashMap<ZBufferKey, GpuCachedZBuffer>,
}

impl GpuRdpRasterSession {
    pub(crate) fn new(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        Self {
            backend: GpuRdpRasterBackend::new(device, queue),
            color_targets: HashMap::new(),
            z_buffers: HashMap::new(),
        }
    }

    /// Cumulative synchronous `device.poll(Wait)` count across this session.
    pub(crate) const fn sync_wait_total(&self) -> u64 {
        self.backend.sync_wait_total()
    }

    pub(crate) fn device(&self) -> &wgpu::Device {
        self.backend.device()
    }

    pub(crate) fn queue(&self) -> &wgpu::Queue {
        self.backend.queue()
    }

    /// Current GPU surface generation for `key` (whether committed or in-flight).
    pub(crate) fn current_color_surface_gen(&self, key: ColorTargetKey) -> Option<SurfaceGeneration> {
        self.color_targets.get(&key).map(|entry| entry.handle.generation())
    }

    /// Current GPU surface generation for `z_key` (whether committed or in-flight).
    pub(crate) fn current_z_surface_gen(&self, z_key: ZBufferKey) -> Option<SurfaceGeneration> {
        self.z_buffers.get(&z_key).map(|entry| entry.handle.generation())
    }

    /// All GPU-resident color keys currently in [`GpuHostSyncState::DirtyOnGpu`]
    /// whose RDRAM footprint overlaps `range`.
    ///
    /// Includes both committed and in-flight task-batch surfaces (used inside
    /// `execute_raw_dpc*` when a later packet/run falls back to CPU).
    pub(crate) fn dirty_color_keys_overlapping(&self, range: PhysicalRange) -> Vec<ColorTargetKey> {
        self.color_targets
            .iter()
            .filter_map(|(&key, entry)| {
                (matches!(entry.sync_state, GpuHostSyncState::DirtyOnGpu(_))
                    && crate::targets::physical_ranges_overlap(key.range(), range))
                .then_some(key)
            })
            .collect()
    }

    /// Committed-only GPU-resident color keys in [`GpuHostSyncState::DirtyOnGpu`]
    /// overlapping `range` (never leaks uncommitted/rolled-back GPU mutations).
    pub(crate) fn dirty_committed_color_keys_overlapping(
        &self,
        range: PhysicalRange,
    ) -> Vec<ColorTargetKey> {
        self.color_targets
            .iter()
            .filter_map(|(&key, entry)| {
                let committed_current = entry
                    .committed
                    .is_some_and(|(_, sg)| sg == entry.handle.generation());
                (committed_current
                    && matches!(entry.sync_state, GpuHostSyncState::DirtyOnGpu(_))
                    && crate::targets::physical_ranges_overlap(key.range(), range))
                .then_some(key)
            })
            .collect()
    }

    /// All GPU-resident `SetZImage` depth keys currently in
    /// [`GpuZHostSyncState::DirtyOnGpu`] whose RDRAM footprint overlaps `range`.
    pub(crate) fn dirty_z_keys_overlapping(&self, range: PhysicalRange) -> Vec<ZBufferKey> {
        self.z_buffers
            .iter()
            .filter_map(|(&z_key, entry)| {
                (matches!(entry.sync_state, GpuZHostSyncState::DirtyOnGpu(_))
                    && z_key.overlaps_range(range))
                .then_some(z_key)
            })
            .collect()
    }

    /// Committed-only GPU-resident depth keys in [`GpuZHostSyncState::DirtyOnGpu`]
    /// overlapping `range` (never leaks uncommitted/rolled-back depth mutations).
    pub(crate) fn dirty_committed_z_keys_overlapping(
        &self,
        range: PhysicalRange,
    ) -> Vec<ZBufferKey> {
        self.z_buffers
            .iter()
            .filter_map(|(&z_key, entry)| {
                let committed_current = entry
                    .committed_surface_gen
                    .is_some_and(|sg| sg == entry.handle.generation());
                (committed_current
                    && matches!(entry.sync_state, GpuZHostSyncState::DirtyOnGpu(_))
                    && z_key.overlaps_range(range))
                .then_some(z_key)
            })
            .collect()
    }

    /// All committed GPU-resident color keys currently in [`GpuHostSyncState::DirtyOnGpu`].
    pub(crate) fn all_dirty_color_keys(&self) -> Vec<ColorTargetKey> {
        self.color_targets
            .iter()
            .filter_map(|(&key, entry)| {
                let committed_current = entry
                    .committed
                    .is_some_and(|(_, sg)| sg == entry.handle.generation());
                (committed_current && matches!(entry.sync_state, GpuHostSyncState::DirtyOnGpu(_)))
                    .then_some(key)
            })
            .collect()
    }

    /// All committed GPU-resident depth keys currently in [`GpuZHostSyncState::DirtyOnGpu`].
    pub(crate) fn all_dirty_z_keys(&self) -> Vec<ZBufferKey> {
        self.z_buffers
            .iter()
            .filter_map(|(&z_key, entry)| {
                let committed_current = entry
                    .committed_surface_gen
                    .is_some_and(|sg| sg == entry.handle.generation());
                (committed_current && matches!(entry.sync_state, GpuZHostSyncState::DirtyOnGpu(_)))
                    .then_some(z_key)
            })
            .collect()
    }

    /// Returns `true` iff `key` is currently dirty AND committed at its latest generation.
    pub(crate) fn is_color_dirty_committed(&self, key: ColorTargetKey) -> bool {
        self.color_targets.get(&key).is_some_and(|entry| {
            entry
                .committed
                .is_some_and(|(_, sg)| sg == entry.handle.generation())
                && matches!(entry.sync_state, GpuHostSyncState::DirtyOnGpu(_))
        })
    }

    /// Clones the GPU-resident `color_cov_buf` handle and its committed
    /// [`SurfaceGeneration`] for zero-readback consumption by `CommittedViState`.
    pub(crate) fn committed_color_buffer_clone(
        &self,
        key: ColorTargetKey,
    ) -> Result<Option<(wgpu::Buffer, SurfaceGeneration)>, RdpRasterError> {
        let Some(entry) = self.color_targets.get(&key) else {
            return Ok(None);
        };
        let Some((_, surface_gen)) = entry.committed else {
            return Ok(None);
        };
        if surface_gen != entry.handle.generation() {
            return Ok(None);
        }
        let buf = self.backend.gpu_color_cov_buffer(&entry.handle)?;
        Ok(Some((buf.clone(), surface_gen)))
    }

    /// Current host-sync state for `key`, or `None` if no GPU surface exists yet.
    pub(crate) fn host_sync_state(&self, key: ColorTargetKey) -> Option<GpuHostSyncState> {
        self.color_targets.get(&key).map(|entry| entry.sync_state)
    }

    /// Current host-sync state for `z_key`, or `None` if no GPU depth buffer exists yet.
    pub(crate) fn z_host_sync_state(&self, z_key: ZBufferKey) -> Option<GpuZHostSyncState> {
        self.z_buffers.get(&z_key).map(|entry| entry.sync_state)
    }

    /// Returns whether the cached GPU color surface for `key` matches the
    /// durable `ColorTargetRegistry` predecessor generation AND has no
    /// uncommitted mutations.
    pub(crate) fn is_color_coherent_with(
        &self,
        key: ColorTargetKey,
        predecessor: Option<TargetGeneration>,
    ) -> bool {
        let Some(predecessor) = predecessor else {
            return false;
        };
        self.color_targets.get(&key).is_some_and(|entry| {
            entry.committed == Some((predecessor, entry.handle.generation()))
        })
    }

    /// Whether an attachment at `key`'s address but of another extent has been
    /// drawn. An attachment that was only compared against still equals its
    /// host seed, so it says nothing about the extent of guest Z.
    pub(crate) fn has_other_drawn_z_extent(&self, key: ZBufferKey) -> bool {
        self.z_buffers.iter().any(|(resident, entry)| {
            resident.address() == key.address()
                && resident.extent() != key.extent()
                && !entry.is_undrawn_seed()
        })
    }

    /// Evicts undrawn attachments other than `keep` that a draw into `keep`
    /// makes stale.
    fn evict_undrawn_z_overlapping(&mut self, keep: ZBufferKey) {
        let doomed: Vec<ZBufferKey> = self
            .z_buffers
            .iter()
            .filter(|(key, entry)| {
                **key != keep && entry.is_undrawn_seed() && key.overlaps_range(keep.range())
            })
            .map(|(key, _)| *key)
            .collect();
        for key in doomed {
            self.invalidate_z(key);
        }
    }

    /// Returns whether the cached GPU depth surface for `z_key` holds a
    /// committed depth generation with no uncommitted speculative writes.
    pub(crate) fn is_z_coherent_committed(&self, z_key: ZBufferKey) -> bool {
        self.z_buffers.get(&z_key).is_some_and(|entry| {
            entry.committed_surface_gen == Some(entry.handle.generation())
        })
    }

    /// Records that `key`'s GPU-resident surface has been committed at
    /// `generation` in `ColorTargetRegistry`, ONLY if its current
    /// `SurfaceGeneration` still matches `expected_surface_gen`.
    pub(crate) fn mark_color_committed(
        &mut self,
        key: ColorTargetKey,
        generation: TargetGeneration,
        expected_surface_gen: SurfaceGeneration,
    ) {
        if let Some(entry) = self.color_targets.get_mut(&key) {
            if entry.handle.generation() == expected_surface_gen {
                entry.committed = Some((generation, expected_surface_gen));
            }
        }
    }

    /// Records that `z_key`'s GPU-resident depth buffer has been committed by
    /// `publish_raw_dpc`, ONLY if its current `SurfaceGeneration` still matches
    /// `expected_surface_gen`.
    pub(crate) fn mark_z_committed(
        &mut self,
        z_key: ZBufferKey,
        expected_surface_gen: SurfaceGeneration,
    ) {
        if let Some(entry) = self.z_buffers.get_mut(&z_key) {
            if entry.handle.generation() == expected_surface_gen {
                entry.committed_surface_gen = Some(expected_surface_gen);
            }
        }
    }

    /// Evicts any cached GPU-resident color surface for `key` and releases its
    /// underlying GPU buffers.
    pub(crate) fn invalidate(&mut self, key: ColorTargetKey) -> bool {
        let Some(entry) = self.color_targets.remove(&key) else {
            return false;
        };
        let _ = self.backend.release_surface(entry.handle);
        true
    }

    /// Evicts any cached GPU-resident depth buffer for `z_key` and releases its
    /// underlying GPU buffers.
    pub(crate) fn invalidate_z(&mut self, z_key: ZBufferKey) -> bool {
        let Some(entry) = self.z_buffers.remove(&z_key) else {
            return false;
        };
        let _ = self.backend.release_z_buffer(entry.handle);
        true
    }

    /// Evicts every committed GPU-resident color surface of a key other than
    /// `keep` whose RDRAM footprint overlaps `range`, mirroring
    /// `ColorTargetRegistry` supersession at publication. A task batch executes
    /// every member before the first publishes, so an uncommitted surface
    /// belongs to a member that publishes later and reseeds from this write.
    pub(crate) fn evict_committed_color_overlapping(
        &mut self,
        range: PhysicalRange,
        keep: Option<ColorTargetKey>,
    ) -> usize {
        let doomed: Vec<ColorTargetKey> = self
            .color_targets
            .iter()
            .filter(|(key, entry)| {
                Some(**key) != keep
                    && entry.committed.is_some()
                    && crate::targets::physical_ranges_overlap(key.range(), range)
            })
            .map(|(key, _)| *key)
            .collect();
        let count = doomed.len();
        for key in doomed {
            let _ = self.invalidate(key);
        }
        count
    }

    /// Evicts every cached GPU-resident depth buffer whose RDRAM footprint
    /// overlaps `range` (except `keep`, when a GPU packet just committed that
    /// exact key) and releases their underlying GPU buffers.
    pub(crate) fn invalidate_z_overlapping_range_except(
        &mut self,
        range: PhysicalRange,
        keep: Option<ZBufferKey>,
    ) -> usize {
        let doomed: Vec<ZBufferKey> = self
            .z_buffers
            .keys()
            .copied()
            .filter(|z_key| Some(*z_key) != keep && z_key.overlaps_range(range))
            .collect();
        let count = doomed.len();
        for z_key in doomed {
            let _ = self.invalidate_z(z_key);
        }
        count
    }

    /// Evicts every cached GPU-resident color surface AND depth buffer whose
    /// RDRAM footprint overlaps `range`, releasing their underlying GPU buffers.
    pub(crate) fn invalidate_overlapping_range(&mut self, range: PhysicalRange) -> usize {
        let doomed_color: Vec<ColorTargetKey> = self
            .color_targets
            .keys()
            .copied()
            .filter(|key| crate::targets::physical_ranges_overlap(key.range(), range))
            .collect();
        let mut count = 0usize;
        for key in doomed_color {
            if self.invalidate(key) {
                count += 1;
            }
        }
        count + self.invalidate_z_overlapping_range_except(range, None)
    }

    /// Submits one validated [`RdpDrawBatch`] to the GPU-resident color surface
    /// for `batch.target_key()` and optional shared `SetZImage` depth buffer,
    /// creating and seeding either surface only on first touch.
    ///
    /// Performs **0** `device.poll(Wait)` stalls. If `submit_batch` fails,
    /// prior sync states are preserved and newly created surfaces are released.
    pub(crate) fn submit_batch(
        &mut self,
        seed_if_missing: SurfaceSeed<'_>,
        depth_attachment: DepthAttachmentSeed<'_>,
        batch: &RdpDrawBatch,
    ) -> Result<BatchSubmitFences, RdpRasterError> {
        let key = batch.target_key();
        let created_color = !self.color_targets.contains_key(&key);
        if created_color {
            let handle = self.backend.create_surface(key, seed_if_missing)?;
            self.color_targets.insert(
                key,
                GpuCachedColorTarget {
                    handle,
                    sync_state: GpuHostSyncState::Clean,
                    committed: None,
                    cached_host: None,
                },
            );
        }
        let (z_key_opt, created_z) = match depth_attachment {
            DepthAttachmentSeed::None => (None, false),
            DepthAttachmentSeed::Bound {
                key: z_key,
                seed_if_missing: z_seed,
            } => {
                let created = !self.z_buffers.contains_key(&z_key);
                if created {
                    match self.backend.create_z_buffer(z_key, z_seed) {
                        Ok(handle) => {
                            let initial_gen = handle.generation();
                            self.z_buffers.insert(
                                z_key,
                                GpuCachedZBuffer {
                                    handle,
                                    sync_state: GpuZHostSyncState::Clean,
                                    committed_surface_gen: Some(initial_gen),
                                    cached_host: None,
                                },
                            );
                        }
                        Err(err) => {
                            if created_color {
                                let _ = self.invalidate(key);
                            }
                            return Err(err);
                        }
                    }
                }
                (Some(z_key), created)
            }
        };

        let updates_depth = batch.updates_depth();
        let color_entry = self
            .color_targets
            .get_mut(&key)
            .expect("color target inserted or already present");
        let submit_result = match z_key_opt {
            None => self.backend.submit_batch(
                &mut color_entry.handle,
                RdpBatchDepthAttachment::None,
                batch,
            ),
            Some(z_key) => {
                let z_entry = self
                    .z_buffers
                    .get_mut(&z_key)
                    .expect("z_buffer inserted or already present");
                self.backend.submit_batch(
                    &mut color_entry.handle,
                    RdpBatchDepthAttachment::Bound(&mut z_entry.handle),
                    batch,
                )
            }
        };

        match submit_result {
            Ok(fences) => {
                color_entry.sync_state = GpuHostSyncState::DirtyOnGpu(fences.color_fence());
                color_entry.committed = None;
                color_entry.cached_host = None;
                if let (Some(z_key), Some(z_fence)) = (z_key_opt, fences.depth_fence()) {
                    if updates_depth {
                        if let Some(z_entry) = self.z_buffers.get_mut(&z_key) {
                            z_entry.sync_state = GpuZHostSyncState::DirtyOnGpu(z_fence);
                            z_entry.committed_surface_gen = None;
                            z_entry.cached_host = None;
                        }
                        self.evict_undrawn_z_overlapping(z_key);
                    }
                }
                Ok(fences)
            }
            Err(err) => {
                if created_color {
                    let _ = self.invalidate(key);
                }
                if created_z {
                    if let Some(z_key) = z_key_opt {
                        let _ = self.invalidate_z(z_key);
                    }
                }
                Err(err)
            }
        }
    }

    /// Submits one validated [`RdpDrawBatch`] reusing an already-resident GPU
    /// color surface for `batch.target_key()` without touching host seed bytes.
    ///
    /// Fails loudly with [`RdpRasterError::GpuUnsupported`] if `batch.target_key()`
    /// is not currently GPU-resident (never silently fabricates a zeroed seed).
    pub(crate) fn submit_batch_reusing_resident(
        &mut self,
        depth_attachment: DepthAttachmentSeed<'_>,
        batch: &RdpDrawBatch,
    ) -> Result<BatchSubmitFences, RdpRasterError> {
        let key = batch.target_key();
        if !self.color_targets.contains_key(&key) {
            return Err(RdpRasterError::GpuUnsupported(
                "submit_batch_reusing_resident requires an already GPU-resident color surface"
                    .to_string(),
            ));
        }
        self.submit_batch(SurfaceSeed::ZeroedFullCoverage, depth_attachment, batch)
    }

    /// Lazily reads back host bytes and coverage for `key` if and only if the
    /// GPU color surface is [`GpuHostSyncState::DirtyOnGpu`].
    pub(crate) fn materialize_lazy(
        &mut self,
        key: ColorTargetKey,
    ) -> Result<Option<SurfaceReadback>, RdpRasterError> {
        let Some(entry) = self.color_targets.get_mut(&key) else {
            return Ok(None);
        };
        let GpuHostSyncState::DirtyOnGpu(fence) = entry.sync_state else {
            return Ok(None);
        };
        let readback = self.backend.readback_surface(&entry.handle, fence)?;
        entry.sync_state = GpuHostSyncState::Clean;
        entry.cached_host = Some(readback.clone());
        Ok(Some(readback))
    }

    /// Returns committed host bytes for `key`, reading back from GPU if still
    /// dirty or reusing the cached readback for the same committed generation
    /// with 0 GPU waits. Returns `Ok(None)` if `key` is absent or uncommitted.
    pub(crate) fn materialize_or_cached_committed(
        &mut self,
        key: ColorTargetKey,
    ) -> Result<Option<(SurfaceGeneration, SurfaceReadback)>, RdpRasterError> {
        let Some(entry) = self.color_targets.get_mut(&key) else {
            return Ok(None);
        };
        let current_gen = entry.handle.generation();
        if !entry.committed.is_some_and(|(_, sg)| sg == current_gen) {
            return Ok(None);
        }
        if let GpuHostSyncState::DirtyOnGpu(fence) = entry.sync_state {
            let readback = self.backend.readback_surface(&entry.handle, fence)?;
            entry.sync_state = GpuHostSyncState::Clean;
            entry.cached_host = Some(readback.clone());
            return Ok(Some((current_gen, readback)));
        }
        Ok(entry.cached_host.clone().map(|rb| (current_gen, rb)))
    }

    /// Lazily reads back host depth cells for `z_key` if and only if the GPU
    /// depth surface is [`GpuZHostSyncState::DirtyOnGpu`].
    pub(crate) fn materialize_z_lazy(
        &mut self,
        z_key: ZBufferKey,
    ) -> Result<Option<ZBufferReadback>, RdpRasterError> {
        let Some(entry) = self.z_buffers.get_mut(&z_key) else {
            return Ok(None);
        };
        let GpuZHostSyncState::DirtyOnGpu(fence) = entry.sync_state else {
            return Ok(None);
        };
        let readback = self.backend.readback_z_buffer(&entry.handle, fence)?;
        entry.sync_state = GpuZHostSyncState::Clean;
        entry.cached_host = Some(readback.clone());
        Ok(Some(readback))
    }

    /// Returns committed host depth cells for `z_key`, reading back from GPU if
    /// still dirty or reusing the cached readback for the same committed
    /// generation with 0 GPU waits. Returns `Ok(None)` if absent or uncommitted.
    pub(crate) fn materialize_z_or_cached_committed(
        &mut self,
        z_key: ZBufferKey,
    ) -> Result<Option<ZBufferReadback>, RdpRasterError> {
        let Some(entry) = self.z_buffers.get_mut(&z_key) else {
            return Ok(None);
        };
        let current_gen = entry.handle.generation();
        if !entry
            .committed_surface_gen
            .is_some_and(|sg| sg == current_gen)
        {
            return Ok(None);
        }
        if let GpuZHostSyncState::DirtyOnGpu(fence) = entry.sync_state {
            let readback = self.backend.readback_z_buffer(&entry.handle, fence)?;
            entry.sync_state = GpuZHostSyncState::Clean;
            entry.cached_host = Some(readback.clone());
            return Ok(Some(readback));
        }
        Ok(entry.cached_host.clone())
    }

    /// Exposes the device-resident `u32`-packed color+coverage storage buffer
    /// for zero-readback consumption by downstream GPU passes (e.g. VI scanout).
    pub(crate) fn gpu_color_cov_buffer(
        &self,
        key: ColorTargetKey,
    ) -> Result<Option<&wgpu::Buffer>, RdpRasterError> {
        let Some(entry) = self.color_targets.get(&key) else {
            return Ok(None);
        };
        self.backend.gpu_color_cov_buffer(&entry.handle).map(Some)
    }

    /// Exposes the device-resident `u32`-packed depth storage buffer for `z_key`.
    pub(crate) fn gpu_z_buffer(
        &self,
        z_key: ZBufferKey,
    ) -> Result<Option<&wgpu::Buffer>, RdpRasterError> {
        let Some(entry) = self.z_buffers.get(&z_key) else {
            return Ok(None);
        };
        self.backend.gpu_z_buffer(&entry.handle).map(Some)
    }
}
