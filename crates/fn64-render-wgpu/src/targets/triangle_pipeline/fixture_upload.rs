//! Each draw owns disjoint, device-aligned vertex and parameter ranges in a
//! page. A page is uploaded once before its draws are encoded.
//!
//! TMEM bytes and validity words (bindings 2 and 3) live in a shared pool
//! instead. Draws whose `TmemGpuProjection`s are exactly equal bind the same
//! pool entry. The upload encoding is a bijection of the projection, so equal
//! projections mean equal uploaded bytes. Hashes only choose a bucket. Every
//! hit is confirmed by full equality, so a collision can never alias two
//! images. New and recycled slots are written before draw submission on the
//! same queue. Other slots retain their bytes across submissions.
//!
//! Entry indices persist across fields, so a recurring image keeps its pool
//! offset and the slot's cached bind group stays valid. An entry that goes
//! unused for `TMEM_ENTRY_LIFETIME_FIELDS` consecutive fields is evicted and
//! its index recycled. Allocated pages retain their high-water capacity.
//! Fixed-size GPU pages keep existing bindings valid as the pool grows.

use std::collections::HashMap;

use super::device::GpuDevice;
use super::host_replay::{can_batch_host_draws, HostDrawState, HOST_BLOCK_BYTES};
use super::params::{
    fragment_alpha_compare_params_bytes, fragment_blend_params_bytes,
    fragment_combine_params_bytes, fragment_coverage_params_bytes, fragment_material_params_bytes,
    raster_params_bytes, ALPHA_COMPARE_PARAMS_BYTES, BLEND_PARAMS_BYTES, COMBINE_PARAMS_BYTES,
    COVERAGE_PARAMS_BYTES, MATERIAL_PARAMS_BYTES, RASTER_PARAMS_BYTES, TMEM_BYTES_BUFFER_SIZE,
    TMEM_VALIDITY_BUFFER_SIZE,
};
use super::presentation::rect_presentation_uv_bounds;
use super::{RasterVertex, TriangleFixture, TrianglePipelineError};
use crate::tmem::{TileBindingParams, TmemGpuProjection, TILE_BINDING_PARAMS_BYTES};

pub(super) const DRAWS_PER_PAGE: usize = 128;
pub(super) const TMEM_ENTRY_LIFETIME_FIELDS: u64 = 8;
const TMEM: usize = 2;
const VALIDITY: usize = 3;
const VERTICES: usize = 9;
const VERTEX_BYTES: usize = core::mem::size_of::<RasterVertex>();
const SIZES: [u64; 10] = [
    RASTER_PARAMS_BYTES,
    COMBINE_PARAMS_BYTES,
    TMEM_BYTES_BUFFER_SIZE,
    TMEM_VALIDITY_BUFFER_SIZE,
    TILE_BINDING_PARAMS_BYTES,
    ALPHA_COMPARE_PARAMS_BYTES,
    COVERAGE_PARAMS_BYTES,
    MATERIAL_PARAMS_BYTES,
    BLEND_PARAMS_BYTES,
    (3 * VERTEX_BYTES) as u64,
];
const PAGE_REGIONS: [usize; 8] = [0, 1, 4, 5, 6, 7, 8, VERTICES];

pub(super) struct FixtureLayout {
    offsets: [u64; 10],
    stride: u64,
    pool_validity: u64,
    pool_stride: u64,
    host_stride: u64,
}

impl FixtureLayout {
    pub(super) fn new(limits: &wgpu::Limits) -> Self {
        let alignment = limits
            .min_uniform_buffer_offset_alignment
            .max(limits.min_storage_buffer_offset_alignment) as u64;
        let mut stride = 0;
        let mut offsets = [0; 10];
        for region in PAGE_REGIONS {
            offsets[region] = stride;
            stride += SIZES[region].next_multiple_of(alignment);
        }
        let pool_validity = SIZES[TMEM].next_multiple_of(alignment);
        Self {
            offsets,
            stride,
            pool_validity,
            pool_stride: pool_validity + SIZES[VALIDITY].next_multiple_of(alignment),
            host_stride: HOST_BLOCK_BYTES.next_multiple_of(alignment),
        }
    }

    fn encode(
        &self,
        dest: &mut [u8],
        f: &TriangleFixture,
        tile_override: Option<TileBindingParams>,
        row_stride_words: u32,
        allow_sprite_filter: bool,
    ) {
        let mut put = |index: usize, bytes: &[u8]| {
            debug_assert_eq!(bytes.len() as u64, SIZES[index]);
            let at = self.offsets[index] as usize;
            dest[at..at + bytes.len()].copy_from_slice(bytes);
        };
        let sprite_filter = if allow_sprite_filter {
            f.sprite_filter
        } else {
            crate::PresentationSpriteFilter::Off
        };
        let rect_bounds = if allow_sprite_filter {
            rect_presentation_uv_bounds(f)
        } else {
            None
        };
        let tile_binding = if allow_sprite_filter {
            tile_override
                .unwrap_or(f.tile_binding)
                .with_presentation_row_stride_clamp()
        } else {
            f.tile_binding
        };
        put(0, &raster_params_bytes(f.raster_params, f.is_rect));
        put(
            1,
            &fragment_combine_params_bytes(
                f.combine_params,
                f.point_sampling,
                f.is_rect,
                sprite_filter,
                rect_bounds,
            ),
        );
        put(4, &tile_binding.to_bytes());
        put(
            5,
            &fragment_alpha_compare_params_bytes(f.alpha_compare_mode, f.blend_color),
        );
        put(
            6,
            &fragment_coverage_params_bytes(
                f.coverage_destination,
                f.image_read_enabled,
                f.force_blend,
                f.antialias_enabled,
                f.coverage_times_alpha,
                f.alpha_coverage_select,
            ),
        );
        put(
            7,
            &fragment_material_params_bytes(f.env_color, f.prim_color),
        );
        put(
            8,
            &fragment_blend_params_bytes(f.blend_params, row_stride_words),
        );
        let start = self.offsets[VERTICES] as usize;
        for (out, vertex) in dest[start..start + SIZES[VERTICES] as usize]
            .chunks_exact_mut(VERTEX_BYTES)
            .zip(f.vertices)
        {
            out.copy_from_slice(&vertex.to_bytes());
        }
    }

    fn encode_tmem(&self, dest: &mut [u8], tmem: &TmemGpuProjection) {
        dest.fill(0);
        dest[..tmem.bytes.len()].copy_from_slice(&tmem.bytes);
        let validity = &mut dest[self.pool_validity as usize..][..SIZES[VALIDITY] as usize];
        for (out, word) in validity.chunks_exact_mut(4).zip(tmem.validity_words) {
            out.copy_from_slice(&word.to_le_bytes());
        }
    }
}

struct PoolEntry {
    image: Box<TmemGpuProjection>,
    hash: u64,
    generation: u64,
    last_field: u64,
    live: bool,
}

pub(super) struct TmemPool {
    entries: Vec<PoolEntry>,
    buckets: HashMap<u64, Vec<u32>>,
    free: Vec<u32>,
    mirror: Vec<u8>,
    field: u64,
    next_generation: u64,
    hash: fn(&TmemGpuProjection) -> u64,
    buffers: Vec<wgpu::Buffer>,
    dirty_pages: std::collections::BTreeMap<usize, std::ops::Range<usize>>,
}

fn content_hash(image: &TmemGpuProjection) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = 0u64;
    for chunk in image.bytes.chunks_exact(8) {
        let word = u64::from_le_bytes(chunk.try_into().unwrap());
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    for pair in image.validity_words.chunks_exact(2) {
        let word = u64::from(pair[0]) | (u64::from(pair[1]) << 32);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    h
}

impl TmemPool {
    fn with_hash(hash: fn(&TmemGpuProjection) -> u64) -> Self {
        Self {
            entries: Vec::new(),
            buckets: HashMap::new(),
            free: Vec::new(),
            mirror: Vec::new(),
            field: 0,
            next_generation: 1,
            hash,
            buffers: Vec::new(),
            dirty_pages: Default::default(),
        }
    }

    fn begin_field(&mut self) {
        self.field += 1;
        for (index, entry) in self.entries.iter_mut().enumerate() {
            if entry.live && entry.last_field + TMEM_ENTRY_LIFETIME_FIELDS < self.field {
                entry.live = false;
                let bucket = self.buckets.get_mut(&entry.hash).unwrap();
                bucket.retain(|&i| i as usize != index);
                if bucket.is_empty() {
                    self.buckets.remove(&entry.hash);
                }
                self.free.push(index as u32);
            }
        }
    }

    fn intern(&mut self, layout: &FixtureLayout, image: &TmemGpuProjection) -> u32 {
        let hash = (self.hash)(image);
        let bucket = self.buckets.entry(hash).or_default();
        if let Some(&index) = bucket
            .iter()
            .find(|&&i| *self.entries[i as usize].image == *image)
        {
            self.entries[index as usize].last_field = self.field;
            return index;
        }
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let entry = PoolEntry {
            image: Box::new(*image),
            hash,
            generation,
            last_field: self.field,
            live: true,
        };
        let stride = layout.pool_stride as usize;
        let index = match self.free.pop() {
            Some(index) => {
                self.entries[index as usize] = entry;
                index
            }
            None => {
                self.entries.push(entry);
                self.mirror.resize(self.entries.len() * stride, 0);
                (self.entries.len() - 1) as u32
            }
        };
        bucket.push(index);
        let at = index as usize * stride;
        layout.encode_tmem(&mut self.mirror[at..at + stride], image);
        let page = index as usize / DRAWS_PER_PAGE;
        let slot = index as usize % DRAWS_PER_PAGE;
        let range = self.dirty_pages.entry(page).or_insert(slot..slot + 1);
        range.start = range.start.min(slot);
        range.end = range.end.max(slot + 1);
        index
    }

    fn flush(&mut self, layout: &FixtureLayout, device: &wgpu::Device, queue: &wgpu::Queue) {
        let stride = layout.pool_stride as usize;
        while self.buffers.len() < self.entries.len().div_ceil(DRAWS_PER_PAGE) {
            self.buffers
                .push(device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("fn64-triangle-tmem-pool-page"),
                    size: layout.pool_stride * DRAWS_PER_PAGE as u64,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
        }
        for (page, slots) in std::mem::take(&mut self.dirty_pages) {
            let base = page * DRAWS_PER_PAGE * stride;
            let bytes = slots.start * stride..slots.end * stride;
            queue.write_buffer(
                &self.buffers[page],
                bytes.start as u64,
                &self.mirror[base + bytes.start..base + bytes.end],
            );
        }
    }
}

struct FixturePage {
    buffer: wgpu::Buffer,
    entries: Box<[u32]>,
    nonreading_groups: Box<[Option<(u32, wgpu::BindGroup)>]>,
    host: Option<HostPage>,
}

/// One host-replay block per draw slot, and the bind groups naming them.
struct HostPage {
    buffer: wgpu::Buffer,
    groups: Box<[Option<(u32, wgpu::BindGroup)>]>,
}

/// Separate from the retained color/depth attachment budget. Include idle
/// pages and round every growth request to the GPU allocation granularity.
#[derive(Clone, Copy)]
struct HostUploadCapacity(u64);

impl HostUploadCapacity {
    const DEFAULT: Self = Self(256 * 1024 * 1024);
}

pub(super) struct FixtureUpload {
    pages: Vec<FixturePage>,
    pool: TmemPool,
    scratch: Vec<u8>,
    host_vertices: Option<wgpu::Buffer>,
    /// Merged host draw runs `(representative_index, first_vertex, vertex_count)`.
    host_batches: Vec<(usize, u32, u32)>,
    host_vertex_scratch: Vec<u8>,
}

impl FixtureUpload {
    pub(super) fn new() -> Self {
        Self {
            pages: Vec::new(),
            pool: TmemPool::with_hash(content_hash),
            scratch: Vec::new(),
            host_vertices: None,
            host_batches: Vec::new(),
            host_vertex_scratch: Vec::new(),
        }
    }

    /// Total resident GPU buffer bytes currently allocated across fixture pages,
    /// host-replay pages, and the shared TMEM pool.
    pub(super) fn resident_bytes(&self) -> u64 {
        let pages_bytes: u64 = self
            .pages
            .iter()
            .map(|p| {
                p.buffer
                    .size()
                    .saturating_add(p.host.as_ref().map_or(0, |h| h.buffer.size()))
            })
            .fold(0u64, u64::saturating_add);
        let pool_bytes: u64 = self
            .pool
            .buffers
            .iter()
            .map(wgpu::Buffer::size)
            .fold(0u64, u64::saturating_add);
        let host_vb_bytes = self.host_vertices.as_ref().map_or(0, wgpu::Buffer::size);
        pages_bytes
            .saturating_add(pool_bytes)
            .saturating_add(host_vb_bytes)
    }

    pub(super) fn upload(
        &mut self,
        layout: &FixtureLayout,
        gpu: &GpuDevice,
        fixtures: &[TriangleFixture],
        host_states: Option<&[HostDrawState]>,
        row_stride_words: u32,
        allow_sprite_filter: bool,
    ) {
        let device = &gpu.device;
        let queue = &gpu.queue;
        self.pool.begin_field();
        let mut previous: Option<(&TmemGpuProjection, u32)> = None;
        for (i, draws) in fixtures.chunks(DRAWS_PER_PAGE).enumerate() {
            let page_base = i * DRAWS_PER_PAGE;
            if self
                .pages
                .get(i)
                .is_none_or(|p| p.nonreading_groups.len() < draws.len())
            {
                let capacity = draws.len().next_power_of_two();
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("fn64-triangle-fixture-page"),
                    size: layout.stride * capacity as u64,
                    usage: wgpu::BufferUsages::VERTEX
                        | wgpu::BufferUsages::UNIFORM
                        | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let page = FixturePage {
                    buffer,
                    entries: vec![0; capacity].into_boxed_slice(),
                    nonreading_groups: vec![None; capacity].into_boxed_slice(),
                    host: None,
                };
                if i == self.pages.len() {
                    self.pages.push(page);
                } else {
                    self.pages[i] = page;
                }
            }
            let page = &mut self.pages[i];
            let stride = layout.stride as usize;
            self.scratch.resize(draws.len() * stride, 0);
            for (slot, (bytes, fixture)) in
                self.scratch.chunks_exact_mut(stride).zip(draws).enumerate()
            {
                let tile_override = host_states
                    .and_then(|states| states.get(page_base + slot))
                    .and_then(|state| state.tile_binding_override);
                layout.encode(
                    bytes,
                    fixture,
                    tile_override,
                    row_stride_words,
                    allow_sprite_filter,
                );
                let entry = match previous {
                    Some((image, entry)) if *image == fixture.tmem => entry,
                    _ => self.pool.intern(layout, &fixture.tmem),
                };
                previous = Some((&fixture.tmem, entry));
                page.entries[slot] = entry;
            }
            queue.write_buffer(&page.buffer, 0, &self.scratch);
        }
        self.pool.flush(layout, device, queue);
    }

    /// The previous submission has retired on the worker. On pressure,
    /// recycle older TMEM entries before refusing the new optional field.
    /// Preserve generations and GPU page identity for cached bind groups.
    fn admit_host_upload(
        &mut self,
        layout: &FixtureLayout,
        vertex_capacity: u64,
        capacity: HostUploadCapacity,
    ) -> Result<(), TrianglePipelineError> {
        let mut live = self.resident_bytes();
        let old_vertices = self.host_vertices.as_ref().map_or(0, wgpu::Buffer::size);
        live = live.saturating_add(vertex_capacity.saturating_sub(old_vertices));
        for (i, batch) in self.host_batches.chunks(DRAWS_PER_PAGE).enumerate() {
            let page = self.pages.get(i);
            let slots = batch
                .len()
                .next_power_of_two()
                .max(page.map_or(0, |p| p.entries.len())) as u64;
            let bytes = (layout.stride + layout.host_stride) * slots;
            let old = page.map_or(0, |p| {
                p.buffer.size() + p.host.as_ref().map_or(0, |h| h.buffer.size())
            });
            live = live.saturating_add(bytes.saturating_sub(old));
        }
        // At most one new projection per batch. A field whose projections
        // all differ must still fit even with a completely cold cache.
        let page_bytes = layout.pool_stride * DRAWS_PER_PAGE as u64;
        let held = self.pool.buffers.len();
        let projected = |entries: usize| {
            let growth = entries.div_ceil(DRAWS_PER_PAGE).saturating_sub(held);
            live.saturating_add(page_bytes.saturating_mul(growth as u64))
        };
        let batches = self.host_batches.len();
        let used = self.pool.entries.len() - self.pool.free.len();
        if projected(used.saturating_add(batches)) > capacity.0 {
            let requested = projected(batches);
            if requested > capacity.0 {
                return Err(TrianglePipelineError::PresentationUploadBudget {
                    requested,
                    cap: capacity.0,
                });
            }
            self.pool.entries.clear();
            self.pool.free.clear();
            self.pool.buckets.clear();
            self.pool.mirror.clear();
        }
        Ok(())
    }

    /// Coalesce consecutive identical-state non-rect host draws into
    /// multi-triangle vertex runs, uploading one fixture/host-block slot per
    /// merged batch and one contiguous vertex buffer for the entire pass.
    pub(super) fn upload_host_batched(
        &mut self,
        layout: &FixtureLayout,
        gpu: &GpuDevice,
        fixtures: &[TriangleFixture],
        states: &[HostDrawState],
        row_stride_words: u32,
    ) -> Result<(), TrianglePipelineError> {
        self.host_batches.clear();
        self.host_vertex_scratch.clear();
        let mut vertex_cursor = 0u32;
        for (idx, (fixture, state)) in fixtures.iter().zip(states).enumerate() {
            let extra = usize::from(state.extra_triangle_count);
            debug_assert!(extra <= state.extra_triangles.len());
            let added_vertices = (1 + extra as u32) * 3;
            for vertex in fixture.vertices {
                self.host_vertex_scratch
                    .extend_from_slice(&vertex.to_bytes());
            }
            for tri in &state.extra_triangles[..extra] {
                for vertex in *tri {
                    self.host_vertex_scratch
                        .extend_from_slice(&vertex.to_bytes());
                }
            }
            if let Some(last) = self.host_batches.last_mut() {
                if can_batch_host_draws(&fixtures[last.0], &states[last.0], fixture, state) {
                    last.2 += added_vertices;
                    vertex_cursor += added_vertices;
                    continue;
                }
            }
            self.host_batches.push((idx, vertex_cursor, added_vertices));
            vertex_cursor += added_vertices;
        }
        self.pool.begin_field();
        let needed = self.host_vertex_scratch.len() as u64;
        let size = needed.next_power_of_two().max(4096);
        self.admit_host_upload(layout, size, HostUploadCapacity::DEFAULT)?;
        if needed != 0 {
            if self
                .host_vertices
                .as_ref()
                .is_none_or(|buf| buf.size() < needed)
            {
                self.host_vertices = None;
                self.host_vertices = Some(gpu.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("fn64-host-replay-vertices"),
                    size,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
            let buf = self.host_vertices.as_ref().expect("buffer ensured");
            gpu.queue.write_buffer(buf, 0, &self.host_vertex_scratch);
        }

        let device = &gpu.device;
        let queue = &gpu.queue;
        let mut previous: Option<(&TmemGpuProjection, u32)> = None;
        for (i, batch_chunk) in self.host_batches.chunks(DRAWS_PER_PAGE).enumerate() {
            if self
                .pages
                .get(i)
                .is_none_or(|p| p.nonreading_groups.len() < batch_chunk.len())
            {
                self.pages.truncate(i);
                let capacity = batch_chunk.len().next_power_of_two();
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("fn64-triangle-fixture-page"),
                    size: layout.stride * capacity as u64,
                    usage: wgpu::BufferUsages::VERTEX
                        | wgpu::BufferUsages::UNIFORM
                        | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let page = FixturePage {
                    buffer,
                    entries: vec![0; capacity].into_boxed_slice(),
                    nonreading_groups: vec![None; capacity].into_boxed_slice(),
                    host: None,
                };
                self.pages.push(page);
            }
            let page = &mut self.pages[i];
            let stride = layout.stride as usize;
            self.scratch.resize(batch_chunk.len() * stride, 0);
            for (slot, (bytes, &(rep_idx, _, _))) in
                self.scratch.chunks_exact_mut(stride).zip(batch_chunk).enumerate()
            {
                let fixture = &fixtures[rep_idx];
                let tile_override = states[rep_idx].tile_binding_override;
                layout.encode(
                    bytes,
                    fixture,
                    tile_override,
                    row_stride_words,
                    true,
                );
                let entry = match previous {
                    Some((image, entry)) if *image == fixture.tmem => entry,
                    _ => self.pool.intern(layout, &fixture.tmem),
                };
                previous = Some((&fixture.tmem, entry));
                page.entries[slot] = entry;
            }
            queue.write_buffer(&page.buffer, 0, &self.scratch);

            let host = page.host.get_or_insert_with(|| {
                let capacity = page.nonreading_groups.len();
                HostPage {
                    buffer: device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("fn64-host-replay-page"),
                        size: layout.host_stride * capacity as u64,
                        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    }),
                    groups: vec![None; capacity].into_boxed_slice(),
                }
            });
            let host_stride = layout.host_stride as usize;
            self.scratch.resize(batch_chunk.len() * host_stride, 0);
            for (bytes, &(rep_idx, _, _)) in
                self.scratch.chunks_exact_mut(host_stride).zip(batch_chunk)
            {
                for (out, word) in bytes.chunks_exact_mut(4).zip(states[rep_idx].words) {
                    out.copy_from_slice(&word.to_le_bytes());
                }
            }
            queue.write_buffer(&host.buffer, 0, &self.scratch);
        }
        self.pool.flush(layout, device, queue);
        Ok(())
    }

    pub(super) fn host_batches(&self) -> &[(usize, u32, u32)] {
        &self.host_batches
    }

    pub(super) fn clear_host_batches(&mut self) {
        self.host_batches.clear();
    }

    pub(super) fn host_vertex_buffer(&self) -> Option<&wgpu::Buffer> {
        self.host_vertices.as_ref()
    }

    pub(super) fn host_bind_group(
        &mut self,
        index: usize,
        layout: &FixtureLayout,
        device: &wgpu::Device,
        group_layout: &wgpu::BindGroupLayout,
    ) -> wgpu::BindGroup {
        self.group(index, layout, device, group_layout, None, None, true)
    }

    pub(super) fn bind_group(
        &mut self,
        index: usize,
        layout: &FixtureLayout,
        device: &wgpu::Device,
        group_layout: &wgpu::BindGroupLayout,
        dummy_framebuffer: &wgpu::Buffer,
        snapshot: Option<&wgpu::Buffer>,
    ) -> wgpu::BindGroup {
        self.group(
            index,
            layout,
            device,
            group_layout,
            Some(dummy_framebuffer),
            snapshot,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn group(
        &mut self,
        index: usize,
        layout: &FixtureLayout,
        device: &wgpu::Device,
        group_layout: &wgpu::BindGroupLayout,
        dummy_framebuffer: Option<&wgpu::Buffer>,
        snapshot: Option<&wgpu::Buffer>,
        host: bool,
    ) -> wgpu::BindGroup {
        let page = &mut self.pages[index / DRAWS_PER_PAGE];
        let slot = index % DRAWS_PER_PAGE;
        let entry = page.entries[slot];
        let pool = &self.pool.buffers[entry as usize / DRAWS_PER_PAGE];
        let pool_slot = (entry as usize % DRAWS_PER_PAGE) as u64;
        let page_buffer = &page.buffer;
        let build = |framebuffer: wgpu::BufferBinding<'_>| {
            let entries = std::array::from_fn::<_, 10, _>(|binding| {
                let (buffer, offset) = match binding {
                    9 => {
                        return wgpu::BindGroupEntry {
                            binding: 9,
                            resource: wgpu::BindingResource::Buffer(framebuffer.clone()),
                        };
                    }
                    TMEM => (pool, layout.pool_stride * pool_slot),
                    VALIDITY => (pool, layout.pool_stride * pool_slot + layout.pool_validity),
                    _ => (
                        page_buffer,
                        layout.stride * slot as u64 + layout.offsets[binding],
                    ),
                };
                wgpu::BindGroupEntry {
                    binding: binding as u32,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset,
                        size: wgpu::BufferSize::new(SIZES[binding]),
                    }),
                }
            });
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fn64-triangle-pipeline-bind-group"),
                layout: group_layout,
                entries: &entries,
            })
        };

        // Only the permanent dummy framebuffer binding survives the submission.
        // A destination-reading draw binds this field's ordered snapshot.
        if host {
            let page_host = page
                .host
                .as_mut()
                .expect("host blocks precede their bind groups");
            return match &page_host.groups[slot] {
                Some((cached, group)) if *cached == entry => group.clone(),
                _ => {
                    let group = build(wgpu::BufferBinding {
                        buffer: &page_host.buffer,
                        offset: layout.host_stride * slot as u64,
                        size: wgpu::BufferSize::new(HOST_BLOCK_BYTES),
                    });
                    page_host.groups[slot] = Some((entry, group.clone()));
                    group
                }
            };
        }
        if let Some(framebuffer) = snapshot {
            return build(framebuffer.as_entire_buffer_binding());
        }
        match &page.nonreading_groups[slot] {
            Some((cached, group)) if *cached == entry => group.clone(),
            _ => {
                let group = build(
                    dummy_framebuffer
                        .expect("a guest draw binds a framebuffer")
                        .as_entire_buffer_binding(),
                );
                page.nonreading_groups[slot] = Some((entry, group.clone()));
                group
            }
        }
    }

    pub(super) fn entry_key(&self, index: usize) -> (u32, u64) {
        let page = &self.pages[index / DRAWS_PER_PAGE];
        let slot = index % DRAWS_PER_PAGE;
        let entry = page.entries[slot];
        let generation = self.pool.entries[entry as usize].generation;
        (entry, generation)
    }

    pub(super) fn vertices(&self, layout: &FixtureLayout, index: usize) -> wgpu::BufferSlice<'_> {
        let page = &self.pages[index / DRAWS_PER_PAGE];
        let at = layout.stride * (index % DRAWS_PER_PAGE) as u64 + layout.offsets[VERTICES];
        page.buffer.slice(at..at + SIZES[VERTICES])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> FixtureLayout {
        FixtureLayout::new(&wgpu::Limits::default())
    }

    fn image(seed: u8) -> TmemGpuProjection {
        let mut image = TmemGpuProjection {
            bytes: [0; fn64_render_ir::TMEM_BYTES as usize],
            validity_words: [0; crate::TMEM_VALIDITY_WORDS],
        };
        image.bytes[4095] = seed;
        image.validity_words[127] = 1 << 31;
        image
    }

    fn mirror_entry<'a>(pool: &'a TmemPool, layout: &FixtureLayout, index: u32) -> &'a [u8] {
        let stride = layout.pool_stride as usize;
        &pool.mirror[index as usize * stride..][..stride]
    }

    #[cfg(feature = "host-gpu-tests")]
    #[test]
    fn host_upload_reuses_all_resident_buffers_after_warmup() {
        use super::super::{
            tests::covering_triangle_fixture, HostDepthCompare, EMPTY_EXTRA_TRIANGLES, HOST_WORDS,
        };

        let request = crate::UninitializedTrianglePipeline::new(crate::HeadlessBackend::AnyNative);
        let crate::TrianglePipelineDeviceOutcome::Ready(renderer) =
            pollster::block_on(request.request()).unwrap()
        else {
            panic!("host GPU required")
        };
        let gpu = &renderer.gpu;
        let layout = FixtureLayout::new(&gpu.device.limits());
        let mut upload = FixtureUpload::new();
        let mut fixtures = vec![covering_triangle_fixture(); DRAWS_PER_PAGE + 3];
        for (i, fixture) in fixtures.iter_mut().enumerate() {
            fixture.tmem = image(i as u8);
        }
        let states = vec![
            HostDrawState {
                scissor: [0, 0, 8, 8],
                compare: HostDepthCompare::Nearer,
                depth_write: true,
                extra_triangle_count: 0,
                extra_triangles: EMPTY_EXTRA_TRIANGLES,
                tile_binding_override: None,
                words: [0; HOST_WORDS],
            };
            fixtures.len()
        ];
        let buffers = |upload: &FixtureUpload| {
            let mut all = upload.pool.buffers.clone();
            all.push(upload.host_vertices.clone().unwrap());
            for page in &upload.pages {
                all.push(page.buffer.clone());
                all.push(page.host.as_ref().unwrap().buffer.clone());
            }
            all
        };
        upload
            .upload_host_batched(&layout, gpu, &fixtures, &states, 64)
            .unwrap();
        let handles = buffers(&upload);
        assert_eq!(handles.len(), 7);
        let bytes = handles.iter().map(wgpu::Buffer::size).sum::<u64>();
        assert_eq!(upload.resident_bytes(), bytes);
        assert!(bytes <= HostUploadCapacity::DEFAULT.0);
        for _ in 0..10 {
            let submission = gpu.queue.submit([]);
            gpu.device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(renderer.poll_timeout()),
                })
                .unwrap();
            upload
                .upload_host_batched(&layout, gpu, &fixtures, &states, 64)
                .unwrap();
            assert_eq!(buffers(&upload), handles);
            assert_eq!(upload.resident_bytes(), bytes);
        }
    }

    #[test]
    fn host_upload_budget_charges_rounded_pages_and_recycles_old_projections() {
        let layout = layout();
        let mut upload = FixtureUpload::new();
        upload.host_batches.resize(DRAWS_PER_PAGE + 3, (0, 0, 3));
        let total = 4096
            + (DRAWS_PER_PAGE as u64 + 4) * (layout.stride + layout.host_stride)
            + 2 * DRAWS_PER_PAGE as u64 * layout.pool_stride;
        assert_eq!(
            upload.admit_host_upload(&layout, 4096, HostUploadCapacity(total - 1)),
            Err(TrianglePipelineError::PresentationUploadBudget {
                requested: total,
                cap: total - 1,
            })
        );
        assert_eq!(upload.resident_bytes(), 0);
        upload.pool.begin_field();
        for i in 0..DRAWS_PER_PAGE {
            upload.pool.intern(&layout, &image(i as u8));
        }
        upload.pool.dirty_pages.clear();
        let generation = upload.pool.next_generation;
        upload
            .admit_host_upload(&layout, 4096, HostUploadCapacity(total))
            .unwrap();
        assert!(upload.pool.entries.is_empty());
        assert_eq!(upload.pool.intern(&layout, &image(0)), 0);
        assert_eq!(upload.pool.entries[0].generation, generation);
    }

    #[test]
    fn pool_entry_bytes_are_the_per_draw_upload_payload() {
        let layout = layout();
        let mut pool = TmemPool::with_hash(content_hash);
        pool.begin_field();
        let mut source = image(7);
        source.validity_words[3] = 0x8040_2010;
        let index = pool.intern(&layout, &source);
        let entry = mirror_entry(&pool, &layout, index);
        assert_eq!(&entry[..4096], source.byte_words_bytes().as_slice());
        let validity = &entry[layout.pool_validity as usize..][..512];
        assert_eq!(validity, source.validity_words_bytes().as_slice());
    }

    #[test]
    fn colliding_hashes_never_share_an_entry() {
        let layout = layout();
        let mut pool = TmemPool::with_hash(|_| 0);
        pool.begin_field();
        let a = pool.intern(&layout, &image(1));
        let b = pool.intern(&layout, &image(2));
        assert_ne!(a, b);
        assert_eq!(pool.intern(&layout, &image(1)), a);
        assert_eq!(pool.intern(&layout, &image(2)), b);
        assert_ne!(
            mirror_entry(&pool, &layout, a),
            mirror_entry(&pool, &layout, b)
        );
    }

    #[test]
    fn recurring_images_keep_their_entry_until_the_lifetime_expires() {
        let layout = layout();
        let mut pool = TmemPool::with_hash(|_| 0);
        pool.begin_field();
        let kept = pool.intern(&layout, &image(1));
        let dropped = pool.intern(&layout, &image(2));
        for _ in 0..TMEM_ENTRY_LIFETIME_FIELDS {
            pool.begin_field();
            assert_eq!(pool.intern(&layout, &image(1)), kept);
        }
        pool.begin_field();
        assert_eq!(pool.free, [dropped]);
        let recycled = pool.intern(&layout, &image(3));
        assert_eq!(recycled, dropped);
        assert_eq!(pool.intern(&layout, &image(1)), kept);
        assert_eq!(pool.entries.len(), 2);
        assert_eq!(&mirror_entry(&pool, &layout, recycled)[4095], &3);
        let returning = pool.intern(&layout, &image(2));
        assert_eq!(returning, 2);
        assert_eq!(pool.buckets[&0].len(), 3);
    }
}
