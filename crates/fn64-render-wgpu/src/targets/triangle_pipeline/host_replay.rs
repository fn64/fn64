//! Pipelines and pass encoding for the host-resolution replay.
//!
//! A replay draws an ordered slice of a target history in one render pass: scissor and
//! depth mode are per-draw state, and `presentation_host_fragment.wgsl`
//! reduces every blender program to one fixed-function blend, so no draw
//! needs a snapshot of the attachment or a pass of its own.

use super::fixture_upload::FixtureLayout;
use super::submit::{FixtureRunTargets, HdBindGroups};
use super::{RasterVertex, TriangleFixture, TrianglePipelineRenderer, COLOR_FORMAT, DEPTH_FORMAT};
use crate::pipeline_timing::PipelineDevice;
use crate::state::DepthMode;
use crate::tmem::TileBindingParams;

pub(crate) const HOST_WORDS: usize = 16 + 8 * 20;
pub(super) const HOST_BLOCK_BYTES: u64 = HOST_WORDS as u64 * 4;
/// Mirrors `LOD_TILES` in `production/presentation_geometry/host_draw.rs`.
const HOST_FLAG_LOD_TILES: u32 = 1 << 2;

/// How one replayed draw tests depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostDepthCompare {
    Always,
    /// Opaque and interpenetrating surfaces accept a correlated depth.
    Nearer,
    /// Translucent surfaces must be strictly in front.
    InFront,
    /// Decals lie on the surface they mark. A bias toward the viewer stands
    /// in for the RDP's DeltaZ correlation.
    Decal,
}

impl HostDepthCompare {
    pub(crate) const fn of(mode: DepthMode) -> Self {
        match mode {
            DepthMode::Opaque | DepthMode::Interpenetrating => Self::Nearer,
            DepthMode::Translucent => Self::InFront,
            DepthMode::Decal => Self::Decal,
        }
    }

    const ALL: [Self; 4] = [Self::Always, Self::Nearer, Self::InFront, Self::Decal];

    const fn function(self) -> wgpu::CompareFunction {
        match self {
            Self::Always => wgpu::CompareFunction::Always,
            Self::Nearer | Self::Decal => wgpu::CompareFunction::LessEqual,
            Self::InFront => wgpu::CompareFunction::Less,
        }
    }

    fn bias(self) -> wgpu::DepthBiasState {
        match self {
            // Four steps of the RDP's 18-bit depth, in `Depth32Float` units
            // at the far half of the range, plus the surface's own slope.
            Self::Decal => wgpu::DepthBiasState {
                constant: -256,
                slope_scale: -2.0,
                clamp: 0.0,
            },
            _ => wgpu::DepthBiasState::default(),
        }
    }
}

/// The per-draw state a [`TriangleFixture`] cannot carry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HostDrawState {
    /// `x, y, width, height` in attachment pixels, inside the attachment.
    pub(crate) scissor: [u32; 4],
    pub(crate) compare: HostDepthCompare,
    pub(crate) depth_write: bool,
    /// Additional sub-triangles (beyond `TriangleFixture::vertices`) when an
    /// RDP `RawTriangle` tessellates into 2..=4 exact trapezoid triangles.
    pub(crate) extra_triangle_count: u8,
    pub(crate) extra_triangles: [[RasterVertex; 3]; 3],
    /// Optional presentation-only tile binding override (e.g. clamping an
    /// unreached trailing texel at `scale > 1`) while keeping
    /// `TriangleFixture::tile_binding` untouched for HD texture hashing/dumping.
    pub(crate) tile_binding_override: Option<TileBindingParams>,
    /// The block `presentation_host_fragment.wgsl` reads.
    pub(crate) words: [u32; HOST_WORDS],
}

pub(crate) const EMPTY_EXTRA_TRIANGLES: [[RasterVertex; 3]; 3] = [[RasterVertex {
    position: [0.0; 4],
    uv: [0.0; 2],
    color: [0.0; 4],
}; 3]; 3];

/// A replay ready to raster: `states` runs parallel to `fixtures`.
#[derive(Default)]
pub(crate) struct HostReplay {
    pub(crate) fixtures: Vec<TriangleFixture>,
    pub(crate) states: Vec<HostDrawState>,
}

impl HostReplay {
    /// `fs_host` disables TMEM validity and format rejections, and `host_draw`
    /// only sets `TEXEL0`/`TEXEL1` when those base tiles are bound. Only an
    /// `LOD_TILES` draw can dynamically select an unbound mip tile at runtime;
    /// when no draw uses `LOD_TILES`, the status attachment is guaranteed all
    /// `TMEM_SAMPLE_STATUS_OK` and its compute reduction can be skipped.
    pub(super) fn needs_status_check(&self) -> bool {
        self.states
            .iter()
            .any(|state| (state.words[0] & HOST_FLAG_LOD_TILES) != 0)
    }
}

pub(super) struct HostPipelines([wgpu::RenderPipeline; 8]);

impl HostPipelines {
    pub(super) fn new(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        vertex: &wgpu::ShaderModule,
        fragment: &wgpu::ShaderModule,
        sample_count: u32,
        status_format: wgpu::TextureFormat,
    ) -> Self {
        Self(std::array::from_fn(|index| {
            let compare = HostDepthCompare::ALL[index / 2];
            device.recorded_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("fn64-host-replay"),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: vertex,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[Some(RasterVertex::layout())],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: Some(index % 2 == 1),
                    depth_compare: Some(compare.function()),
                    stencil: wgpu::StencilState::default(),
                    bias: compare.bias(),
                }),
                multisample: wgpu::MultisampleState {
                    count: sample_count,
                    ..wgpu::MultisampleState::default()
                },
                fragment: Some(wgpu::FragmentState {
                    module: fragment,
                    entry_point: Some("fs_host"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[
                        Some(wgpu::ColorTargetState {
                            format: COLOR_FORMAT,
                            blend: Some(wgpu::BlendState {
                                color: wgpu::BlendComponent {
                                    src_factor: wgpu::BlendFactor::One,
                                    dst_factor: wgpu::BlendFactor::SrcAlpha,
                                    operation: wgpu::BlendOperation::Add,
                                },
                                alpha: wgpu::BlendComponent::REPLACE,
                            }),
                            write_mask: wgpu::ColorWrites::COLOR,
                        }),
                        Some(wgpu::ColorTargetState {
                            format: status_format,
                            blend: Some(wgpu::BlendState {
                                color: wgpu::BlendComponent {
                                    src_factor: wgpu::BlendFactor::One,
                                    dst_factor: wgpu::BlendFactor::One,
                                    operation: wgpu::BlendOperation::Max,
                                },
                                alpha: wgpu::BlendComponent::REPLACE,
                            }),
                            write_mask: wgpu::ColorWrites::RED,
                        }),
                    ],
                }),
                multiview_mask: None,
                cache: None,
            })
        }))
    }

    fn get(&self, state: &HostDrawState) -> usize {
        let compare = HostDepthCompare::ALL
            .iter()
            .position(|held| *held == state.compare)
            .expect("every comparison has a pipeline");
        compare * 2 + usize::from(state.depth_write)
    }
}

impl TrianglePipelineRenderer {
    /// Encode every draw, in order, in one render pass.
    ///
    /// When `clear_color` is `Some(color)`, the pass clears its color
    /// attachment directly instead of opening a separate seed-clear pass.
    /// Continuations need both the unresolved samples and their depth.
    pub(super) fn encode_host_replay(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        fixtures: &[TriangleFixture],
        states: &[HostDrawState],
        layout: &FixtureLayout,
        targets: FixtureRunTargets<'_>,
        clear_color: Option<wgpu::Color>,
        store_status: bool,
    ) {
        self.fixture_upload
            .upload_host(layout, &self.gpu, fixtures, states);
        let groups: Vec<_> = (0..states.len())
            .map(|index| {
                self.fixture_upload.host_bind_group(
                    index,
                    layout,
                    &self.gpu.device,
                    &self.bind_group_layout,
                )
            })
            .collect();
        let hd_groups = targets
            .hd_bind_groups
            .expect("a host replay binds HD textures");
        let pipelines = self
            .presentation_pipelines
            .as_ref()
            .expect("presentation resources build their pipelines")
            .host(targets.resolve_view.is_some());
        let color_load = clear_color.map_or(wgpu::LoadOp::Load, wgpu::LoadOp::Clear);
        let status_store = if store_status {
            wgpu::StoreOp::Store
        } else {
            wgpu::StoreOp::Discard
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64-host-replay"),
            color_attachments: &[
                Some(wgpu::RenderPassColorAttachment {
                    view: targets.color_view,
                    resolve_target: targets.resolve_view,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: color_load,
                        store: wgpu::StoreOp::Store,
                    },
                }),
                Some(wgpu::RenderPassColorAttachment {
                    view: targets.status_view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: status_store,
                    },
                }),
            ],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: targets.depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: if targets.clear_depth {
                        wgpu::LoadOp::Clear(1.0)
                    } else {
                        wgpu::LoadOp::Load
                    },
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if let HdBindGroups::Shared(shared) = hd_groups {
            pass.set_bind_group(1, shared, &[]);
        }
        let mut bound_pipeline = None;
        let mut bound_scissor = None;
        for (index, state) in states.iter().enumerate() {
            let pipeline = pipelines.get(state);
            if bound_pipeline != Some(pipeline) {
                pass.set_pipeline(&pipelines.0[pipeline]);
                bound_pipeline = Some(pipeline);
            }
            if bound_scissor != Some(state.scissor) {
                let [x, y, width, height] = state.scissor;
                pass.set_scissor_rect(x, y, width, height);
                bound_scissor = Some(state.scissor);
            }
            pass.set_bind_group(0, &groups[index], &[]);
            if let HdBindGroups::PerDraw(per_draw) = hd_groups {
                pass.set_bind_group(1, &per_draw[index], &[]);
            }
            if let Some((slice, vertex_count)) = self.fixture_upload.host_extra_vertices(index) {
                pass.set_vertex_buffer(0, slice);
                pass.draw(0..vertex_count, 0..1);
            } else {
                pass.set_vertex_buffer(0, self.fixture_upload.vertices(layout, index));
                pass.draw(0..3, 0..1);
            }
        }
    }
}
