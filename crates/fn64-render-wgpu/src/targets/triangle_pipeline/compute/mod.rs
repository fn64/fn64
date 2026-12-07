use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::TriangleTargetExtent;
use crate::state::{Color4, PrimColor};
use crate::tmem::{
    TileBindingParams, TmemGpuProjection, TILE_BINDING_PARAMS_BYTES, TMEM_BYTE_WORDS,
    TMEM_VALIDITY_WORDS,
};

mod batch;
mod chain;
#[cfg(all(test, feature = "host-gpu-tests"))]
mod probes;

#[cfg(test)]
pub(super) use chain::{
    for_each_compute_dispatch_word, reconstruct_compute_color_checkpoints,
    validate_compute_color_checkpoints,
};

fn compute_chain_timing_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_COMPUTE_CHAIN_TIMING") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_COMPUTE_CHAIN_TIMING must be exactly 0 or 1, got {value:?}")
            }
            None => false,
        },
    )
}

pub(super) fn compute_gpu_timing_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_COMPUTE_GPU_TIMING") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => panic!("FN64_COMPUTE_GPU_TIMING must be exactly 0 or 1, got {value:?}"),
            None => false,
        },
    )
}

fn compute_chain_timing_lap(mark: &mut Option<Instant>) -> Duration {
    let Some(previous) = *mark else {
        return Duration::ZERO;
    };
    let now = Instant::now();
    *mark = Some(now);
    now.duration_since(previous)
}

pub(super) struct ComputeHotColorBuffers {
    triangle_capacity: u64,
    target_capacity: u64,
    status_capacity: u64,
    tmem_state_capacity: u64,
    work_item_capacity: u64,
    work_triangle_index_capacity: u64,
    target_readback_capacity: u64,
    triangle: wgpu::Buffer,
    params: wgpu::Buffer,
    target: wgpu::Buffer,
    status: wgpu::Buffer,
    work_items: wgpu::Buffer,
    work_triangle_indices: wgpu::Buffer,
    tmem_bytes: wgpu::Buffer,
    tmem_validity: wgpu::Buffer,
    tile: wgpu::Buffer,
    target_readback: wgpu::Buffer,
    status_readback: wgpu::Buffer,
    tmem_group: wgpu::BindGroup,
    compute_group: wgpu::BindGroup,
}

pub(super) struct ChainStatusReadback {
    capacity: u64,
    buffer: wgpu::Buffer,
}

#[derive(Default)]
pub(super) struct ComputeHotColorPlanScratch {
    event_counts: Vec<u32>,
    touched: Vec<bool>,
    interval_words: Vec<u32>,
    event_cursors: Vec<u32>,
    checkpoint_words: Vec<Vec<u32>>,
}

impl ComputeHotColorBuffers {
    fn new(
        device: &wgpu::Device,
        pipeline: &wgpu::ComputePipeline,
        triangle_capacity: u64,
        target_capacity: u64,
        status_capacity: u64,
        tmem_state_capacity: u64,
        work_item_capacity: u64,
        work_triangle_index_capacity: u64,
        target_readback_capacity: u64,
    ) -> Self {
        let create = |label, size, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let triangle = create(
            "fn64-compute-hot-color-triangles",
            triangle_capacity,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let params = create(
            "fn64-compute-hot-color-params",
            32,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let target = create(
            "fn64-compute-hot-color-target",
            target_capacity,
            wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
        );
        let status = create(
            "fn64-compute-hot-color-status",
            status_capacity,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        let work_items = create(
            "fn64-compute-hot-color-work-items",
            work_item_capacity,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let work_triangle_indices = create(
            "fn64-compute-hot-color-work-triangle-indices",
            work_triangle_index_capacity,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let tmem_bytes = create(
            "fn64-compute-hot-color-tmem",
            tmem_state_capacity * TMEM_BYTE_WORDS as u64 * 4,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let tmem_validity = create(
            "fn64-compute-hot-color-tmem-validity",
            tmem_state_capacity * TMEM_VALIDITY_WORDS as u64 * 4,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let tile = create(
            "fn64-compute-hot-color-tile",
            tmem_state_capacity * TILE_BINDING_PARAMS_BYTES,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let target_readback = create(
            "fn64-compute-hot-color-target-readback",
            target_readback_capacity,
            wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        );
        let status_readback = create(
            "fn64-compute-hot-color-status-readback",
            status_capacity,
            wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        );
        let tmem_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-compute-hot-color-tmem-group"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: tmem_bytes.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: tmem_validity.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: tile.as_entire_binding(),
                },
            ],
        });
        let compute_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-compute-hot-color-state-group"),
            layout: &pipeline.get_bind_group_layout(1),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: triangle.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: target.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: status.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: work_items.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: work_triangle_indices.as_entire_binding(),
                },
            ],
        });
        Self {
            triangle_capacity,
            target_capacity,
            status_capacity,
            tmem_state_capacity,
            work_item_capacity,
            work_triangle_index_capacity,
            target_readback_capacity,
            triangle,
            params,
            target,
            status,
            work_items,
            work_triangle_indices,
            tmem_bytes,
            tmem_validity,
            tile,
            target_readback,
            status_readback,
            tmem_group,
            compute_group,
        }
    }

    const fn fits(
        &self,
        triangle_bytes: u64,
        target_bytes: u64,
        status_bytes: u64,
        tmem_state_count: u64,
        work_item_bytes: u64,
        work_triangle_index_bytes: u64,
        target_readback_bytes: u64,
    ) -> bool {
        self.triangle_capacity >= triangle_bytes
            && self.target_capacity >= target_bytes
            && self.status_capacity >= status_bytes
            && self.tmem_state_capacity >= tmem_state_count
            && self.work_item_capacity >= work_item_bytes
            && self.work_triangle_index_capacity >= work_triangle_index_bytes
            && self.target_readback_capacity >= target_readback_bytes
    }
}

/// The edge fields consumed by the integer coverage prototype, in the same
/// order as `compute_triangle_coverage.wgsl`'s `TriangleEdges`. Constructed
/// only from the real raw-triangle decoder; callers cannot supply a partial
/// or float-converted edge set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeCoverageTriangle {
    left_major: bool,
    yl: i32,
    ym: i32,
    yh: i32,
    xl: i32,
    xh: i32,
    xm: i32,
    dxldy: i32,
    dxhdy: i32,
    dxmdy: i32,
    planes: [ComputeAttributePlane; 7],
    env_rgba8: u32,
    prim_rgba8: u32,
    program_id: u32,
}

const COMPUTE_COVERAGE_TRIANGLE_BYTES: u64 = 168;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ComputeAttributePlane {
    base: i32,
    dx: i32,
    de: i32,
    dy: i32,
}

impl From<crate::raw_dpc::triangle_span::AttributePlane> for ComputeAttributePlane {
    fn from(plane: crate::raw_dpc::triangle_span::AttributePlane) -> Self {
        Self {
            base: plane.base,
            dx: plane.dx,
            de: plane.de,
            dy: plane.dy,
        }
    }
}

/// Exact coverage count and first-covered-subsample attribute origin emitted
/// by the integer compute prototype. A zero-coverage pixel has no attribute
/// origin; nonzero coverage always carries one.
#[cfg(all(test, feature = "host-gpu-tests"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeRasterSample {
    pub coverage: u32,
    pub attribute_sample: Option<(i32, i64)>,
    pub plane_values: Option<[i64; 7]>,
}

pub(crate) struct ComputeHotColorBatch<'a> {
    pub(crate) extent: TriangleTargetExtent,
    pub(crate) resident_bytes: &'a [u8],
    pub(crate) triangles: &'a [ComputeCoverageTriangle],
    pub(crate) tmem: &'a TmemGpuProjection,
    pub(crate) tile: TileBindingParams,
}

/// One state-compatible dispatch in an ordered compute-color chain. The
/// chain owns the initial target once and preserves dispatch order while
/// selecting each dispatch's immutable TMEM/tile state on the device.
pub(crate) struct ComputeHotColorDispatch<'a> {
    pub(crate) triangles: &'a [ComputeCoverageTriangle],
    pub(crate) tmem: &'a TmemGpuProjection,
    pub(crate) tile: TileBindingParams,
    /// Exact contiguous target-row band containing every declared write in
    /// this state-compatible batch.
    pub(crate) first_row: u32,
    pub(crate) row_count: u32,
    /// Even-aligned target-column band containing every declared write.
    /// Pair alignment preserves one invocation's exclusive ownership of both
    /// RGBA16 pixels in a packed storage word.
    pub(crate) first_column: u32,
    pub(crate) column_count: u32,
}

impl ComputeCoverageTriangle {
    pub fn from_raw(triangle: crate::RawTriangle) -> Self {
        let mut result = Self {
            // `triangle_span::left_major` proves the decoder's historically
            // named `right_major` accessor is the left-major wire bit.
            left_major: triangle.right_major(),
            yl: triangle.yl() as i32,
            ym: triangle.ym() as i32,
            yh: triangle.yh() as i32,
            xl: triangle.xl(),
            xh: triangle.xh(),
            xm: triangle.xm(),
            dxldy: triangle.dxldy(),
            dxhdy: triangle.dxhdy(),
            dxmdy: triangle.dxmdy(),
            planes: [ComputeAttributePlane {
                base: 0,
                dx: 0,
                de: 0,
                dy: 0,
            }; 7],
            env_rgba8: 0,
            prim_rgba8: 0,
            program_id: 0,
        };
        if let Some(shade) = triangle.shade() {
            for (destination, source) in result.planes[..4]
                .iter_mut()
                .zip(crate::raw_dpc::triangle_span::shade_planes(shade))
            {
                *destination = source.into();
            }
        }
        if let Some(texture) = triangle.texture() {
            for (destination, source) in result.planes[4..]
                .iter_mut()
                .zip(crate::raw_dpc::triangle_span::texture_planes(texture))
            {
                *destination = source.into();
            }
        }
        result
    }

    pub const fn with_material(mut self, environment: Color4, primitive: PrimColor) -> Self {
        self.env_rgba8 = environment.value();
        self.prim_rgba8 = primitive.color().value();
        self
    }

    pub(crate) const fn with_program(mut self, program_id: u32) -> Self {
        self.program_id = program_id;
        self
    }

    fn storage_bytes(self) -> [u8; COMPUTE_COVERAGE_TRIANGLE_BYTES as usize] {
        self.storage_bytes_with_tmem_state(0)
    }

    fn storage_bytes_with_tmem_state(
        self,
        tmem_state_index: u32,
    ) -> [u8; COMPUTE_COVERAGE_TRIANGLE_BYTES as usize] {
        let edge_words = [
            u32::from(self.left_major),
            self.yl as u32,
            self.ym as u32,
            self.yh as u32,
            self.xl as u32,
            self.xh as u32,
            self.xm as u32,
            self.dxldy as u32,
            self.dxhdy as u32,
            self.dxmdy as u32,
        ];
        let mut bytes = [0u8; COMPUTE_COVERAGE_TRIANGLE_BYTES as usize];
        for (index, word) in edge_words.into_iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        for (plane_index, plane) in self.planes.into_iter().enumerate() {
            for (field_index, field) in [plane.base, plane.dx, plane.de, plane.dy]
                .into_iter()
                .enumerate()
            {
                let offset = 40 + plane_index * 16 + field_index * 4;
                bytes[offset..offset + 4].copy_from_slice(&field.to_le_bytes());
            }
        }
        bytes[152..156].copy_from_slice(&self.env_rgba8.to_le_bytes());
        bytes[156..160].copy_from_slice(&self.prim_rgba8.to_le_bytes());
        bytes[160..164].copy_from_slice(&tmem_state_index.to_le_bytes());
        bytes[164..168].copy_from_slice(&self.program_id.to_le_bytes());
        bytes
    }
}
