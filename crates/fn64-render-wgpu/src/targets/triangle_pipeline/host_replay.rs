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
/// Mirrors `LOD_TILES`, `TEXEL0`, `TEXEL1`, and `DETAIL` in
/// `production/presentation_geometry/host_draw.rs`.
const HOST_FLAG_LOD_TILES: u32 = 1 << 2;
const HOST_FLAG_TEXEL0: u32 = 1 << 3;
const HOST_FLAG_TEXEL1: u32 = 1 << 4;
const HOST_FLAG_DETAIL: u32 = 1 << 14;
const HOST_TEX_FILTER_BILINEAR: u32 = 2;
const HOST_TILE_TABLE: usize = 16;
const HOST_TILE_WORDS: usize = 20;
const TILE_WORD_BOUND: usize = 14;
const TILE_WORD_FORMAT: usize = 15;
const TILE_WORD_PIXEL_SIZE: usize = 16;
const TILE_WORD_LUT_MODE: usize = 18;

fn host_tile_format_supported_for_bilinear(format: u32, pixel_size: u32, lut_mode: u32) -> bool {
    if lut_mode == 0 {
        format != 1 && format <= 4 && !(pixel_size == 3 && format != 0)
    } else {
        pixel_size != 3
    }
}

fn host_tile_guaranteed_ok(
    words: &[u32; HOST_WORDS],
    tile_index: u32,
    check_bilinear_format: bool,
) -> bool {
    let at = HOST_TILE_TABLE + ((tile_index & 7) as usize) * HOST_TILE_WORDS;
    if words[at + TILE_WORD_BOUND] == 0 {
        return false;
    }
    if check_bilinear_format {
        return host_tile_format_supported_for_bilinear(
            words[at + TILE_WORD_FORMAT],
            words[at + TILE_WORD_PIXEL_SIZE],
            words[at + TILE_WORD_LUT_MODE],
        );
    }
    true
}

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

/// True iff two consecutive non-rect host draws share 100% identical GPU
/// pipeline, scissor, uniform, tile, host-block, and TMEM state and can
/// therefore be merged into one multi-triangle vertex draw call with
/// bit-identical output.
///
/// Exhaustive destructuring on both `TriangleFixture` and `HostDrawState`
/// ensures any future state field must be accounted for at compile time.
pub(super) fn can_batch_host_draws(
    a: &TriangleFixture,
    sa: &HostDrawState,
    b: &TriangleFixture,
    sb: &HostDrawState,
) -> bool {
    let TriangleFixture {
        vertices: _,
        raster_params: a_raster,
        combine_params: a_combine,
        extent: a_extent,
        tmem: a_tmem,
        tile_binding: a_tile,
        point_sampling: a_point,
        alpha_compare_mode: a_alpha_cmp,
        blend_color: a_blend_color,
        env_color: a_env,
        prim_color: a_prim,
        blend_params: a_blend,
        depth_compare_enabled: a_depth_cmp,
        depth_update_enabled: a_depth_upd,
        coverage_destination: a_cov_dst,
        image_read_enabled: a_img_read,
        force_blend: a_force_blend,
        antialias_enabled: a_aa,
        coverage_times_alpha: a_cov_alpha,
        alpha_coverage_select: a_alpha_cov,
        is_rect: a_rect,
        sprite_filter: a_sprite,
    } = a;
    let TriangleFixture {
        vertices: _,
        raster_params: b_raster,
        combine_params: b_combine,
        extent: b_extent,
        tmem: b_tmem,
        tile_binding: b_tile,
        point_sampling: b_point,
        alpha_compare_mode: b_alpha_cmp,
        blend_color: b_blend_color,
        env_color: b_env,
        prim_color: b_prim,
        blend_params: b_blend,
        depth_compare_enabled: b_depth_cmp,
        depth_update_enabled: b_depth_upd,
        coverage_destination: b_cov_dst,
        image_read_enabled: b_img_read,
        force_blend: b_force_blend,
        antialias_enabled: b_aa,
        coverage_times_alpha: b_cov_alpha,
        alpha_coverage_select: b_alpha_cov,
        is_rect: b_rect,
        sprite_filter: b_sprite,
    } = b;
    let HostDrawState {
        scissor: sa_scissor,
        compare: sa_compare,
        depth_write: sa_depth_write,
        extra_triangle_count: _,
        extra_triangles: _,
        tile_binding_override: sa_tile_override,
        words: sa_words,
    } = sa;
    let HostDrawState {
        scissor: sb_scissor,
        compare: sb_compare,
        depth_write: sb_depth_write,
        extra_triangle_count: _,
        extra_triangles: _,
        tile_binding_override: sb_tile_override,
        words: sb_words,
    } = sb;
    // `TextureRectangle` draws can carry per-rect presentation UV bounds derived
    // from their vertices, so never merge `is_rect` draws across each other.
    if *a_rect || *b_rect {
        return false;
    }
    sa_compare == sb_compare
        && sa_depth_write == sb_depth_write
        && sa_scissor == sb_scissor
        && sa_words[0] == sb_words[0]
        && a_point == b_point
        && a_sprite == b_sprite
        && a_combine == b_combine
        && a_tile == b_tile
        && sa_tile_override == sb_tile_override
        && a_blend == b_blend
        && a_prim == b_prim
        && a_env == b_env
        && a_blend_color == b_blend_color
        && a_raster == b_raster
        && a_extent == b_extent
        && a_alpha_cmp == b_alpha_cmp
        && a_depth_cmp == b_depth_cmp
        && a_depth_upd == b_depth_upd
        && a_cov_dst == b_cov_dst
        && a_img_read == b_img_read
        && a_force_blend == b_force_blend
        && a_aa == b_aa
        && a_cov_alpha == b_cov_alpha
        && a_alpha_cov == b_alpha_cov
        && sa_words == sb_words
        && a_tmem == b_tmem
}

/// A replay ready to raster: `states` runs parallel to `fixtures`.
#[derive(Default)]
pub(crate) struct HostReplay {
    pub(crate) fixtures: Vec<TriangleFixture>,
    pub(crate) states: Vec<HostDrawState>,
}

impl HostReplay {
    /// `fs_host` disables TMEM validity and format rejections (except the
    /// explicit bilinear sampler format guard). Any draw whose reachable
    /// `LOD_TILES` mip range contains an unbound tile, any non-LOD `TEXEL0` or
    /// `TEXEL1` draw whose effective tile is unbound, or any bilinear-filtered
    /// draw on an unsupported format can write a non-OK status. When every
    /// reachable tile is statically verified OK, the status attachment is
    /// guaranteed all `TMEM_SAMPLE_STATUS_OK`, so we skip `StoreOp::Store`,
    /// the status-reduce compute pass, and the synchronous `SyncDiagnostic`
    /// GPU-CPU wait.
    pub(super) fn needs_status_check(&self) -> bool {
        self.fixtures.iter().zip(&self.states).any(|(fixture, state)| {
            let flags = state.words[0];
            let bilinear = (state.words[14] & 3) == HOST_TEX_FILTER_BILINEAR;
            if (flags & HOST_FLAG_LOD_TILES) != 0 {
                let base = state.words[1];
                let max_level = state.words[2];
                let detail = u32::from((flags & HOST_FLAG_DETAIL) != 0);
                let span = max_level.saturating_add(detail).min(7);
                for offset in 0..=span {
                    if !host_tile_guaranteed_ok(&state.words, base.wrapping_add(offset), bilinear) {
                        return true;
                    }
                }
                return false;
            }
            if (flags & HOST_FLAG_TEXEL0) != 0 {
                let tile = state.tile_binding_override.unwrap_or(fixture.tile_binding);
                if tile.bound == 0
                    || (bilinear
                        && !host_tile_format_supported_for_bilinear(
                            tile.format,
                            tile.pixel_size,
                            tile.lut_mode,
                        ))
                {
                    return true;
                }
            }
            if (flags & HOST_FLAG_TEXEL1) != 0
                && !host_tile_guaranteed_ok(&state.words, state.words[1].wrapping_add(1), bilinear)
            {
                return true;
            }
            false
        })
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
        status_format: Option<wgpu::TextureFormat>,
    ) -> Self {
        let color_target = Some(wgpu::ColorTargetState {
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
        });
        let status_target = status_format.map(|format| {
            Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState {
                    color: wgpu::BlendComponent {
                        src_factor: wgpu::BlendFactor::One,
                        dst_factor: wgpu::BlendFactor::One,
                        operation: wgpu::BlendOperation::Max,
                    },
                    alpha: wgpu::BlendComponent::REPLACE,
                }),
                write_mask: wgpu::ColorWrites::RED,
            })
        });
        let (entry_point, targets_with, targets_only) = match status_target {
            Some(status) => ("fs_host", [color_target, status], None),
            None => ("fs_host_color_only", [None, None], Some([color_target])),
        };
        let targets: &[Option<wgpu::ColorTargetState>] = match &targets_only {
            Some(only) => only.as_slice(),
            None => targets_with.as_slice(),
        };
        Self(std::array::from_fn(|index| {
            let compare = HostDepthCompare::ALL[index / 2];
            device.recorded_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(if status_format.is_some() {
                    "fn64-host-replay"
                } else {
                    "fn64-host-replay-color-only"
                }),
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
                    entry_point: Some(entry_point),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets,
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
    /// Encode every draw, in order, in one render pass using the state-batched
    /// runs prepared by `FixtureUpload::upload_host_batched`.
    ///
    /// When `clear_color` is `Some(color)`, the pass clears its color
    /// attachment directly instead of opening a separate seed-clear pass.
    /// Continuations need both the unresolved samples and their depth.
    pub(super) fn encode_host_replay(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        states: &[HostDrawState],
        layout: &FixtureLayout,
        targets: FixtureRunTargets<'_>,
        clear_color: Option<wgpu::Color>,
        store_status: bool,
    ) {
        let batch_count = self.fixture_upload.host_batches().len();
        let groups: Vec<_> = (0..batch_count)
            .map(|batch_idx| {
                self.fixture_upload.host_bind_group(
                    batch_idx,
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
            .host(targets.resolve_view.is_some(), store_status);
        let color_load = clear_color.map_or(wgpu::LoadOp::Load, wgpu::LoadOp::Clear);
        let color_attachment = Some(wgpu::RenderPassColorAttachment {
            view: targets.color_view,
            resolve_target: targets.resolve_view,
            depth_slice: None,
            ops: wgpu::Operations {
                load: color_load,
                store: wgpu::StoreOp::Store,
            },
        });
        let color_only_attachments = [color_attachment.clone()];
        let status_attachments = [
            color_attachment,
            Some(wgpu::RenderPassColorAttachment {
                view: targets.status_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            }),
        ];
        let color_attachments: &[Option<wgpu::RenderPassColorAttachment<'_>>] = if store_status {
            &status_attachments
        } else {
            &color_only_attachments
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64-host-replay"),
            color_attachments,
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
        if let Some(vb) = self.fixture_upload.host_vertex_buffer() {
            pass.set_vertex_buffer(0, vb.slice(..));
        }
        let mut bound_pipeline = None;
        let mut bound_scissor = None;
        for (batch_idx, &(rep_idx, first_vertex, vertex_count)) in
            self.fixture_upload.host_batches().iter().enumerate()
        {
            let state = &states[rep_idx];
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
            pass.set_bind_group(0, &groups[batch_idx], &[]);
            if let HdBindGroups::PerDraw(per_draw) = hd_groups {
                pass.set_bind_group(1, &per_draw[batch_idx], &[]);
            }
            pass.draw(first_vertex..first_vertex + vertex_count, 0..1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::targets::{
        ResolvedFragmentBlendParams, TriangleRasterParams, TriangleTargetExtent,
        EMPTY_EXTRA_TRIANGLES,
    };
    use crate::tmem::{TileBindingParams, TmemGpuProjection};

    fn sample_fixture() -> TriangleFixture {
        TriangleFixture {
            vertices: [RasterVertex {
                position: [0.0, 0.0, 0.5, 1.0],
                uv: [0.0, 0.0],
                color: [1.0, 1.0, 1.0, 1.0],
            }; 3],
            raster_params: TriangleRasterParams {
                resolution: [64.0, 64.0],
                screen_scale: [1.0, 1.0],
                screen_offset: [0.0, 0.0],
            },
            combine_params: crate::CombineParams::from_wire(0, 0),
            extent: TriangleTargetExtent {
                width: 64,
                height: 64,
            },
            tmem: TmemGpuProjection {
                bytes: [0; fn64_render_ir::TMEM_BYTES as usize],
                validity_words: [0; crate::TMEM_VALIDITY_WORDS],
            },
            tile_binding: TileBindingParams {
                bound: 1,
                format: 0,
                pixel_size: 2,
                lut_mode: 0,
                ..TileBindingParams::unbound()
            },
            point_sampling: false,
            alpha_compare_mode: crate::state::AlphaCompare::None,
            blend_color: crate::state::Color4::from_wire(0x0000_00ff),
            env_color: crate::state::Color4::from_wire(0xffff_ffff),
            prim_color: crate::state::PrimColor::from_wire(0, 0xffff_ffff),
            blend_params: ResolvedFragmentBlendParams::NO_OP,
            depth_compare_enabled: true,
            depth_update_enabled: true,
            coverage_destination: crate::state::CoverageDestination::Clamp,
            image_read_enabled: false,
            force_blend: false,
            antialias_enabled: false,
            coverage_times_alpha: false,
            alpha_coverage_select: false,
            is_rect: false,
            sprite_filter: crate::PresentationSpriteFilter::Off,
        }
    }

    fn sample_state() -> HostDrawState {
        HostDrawState {
            scissor: [0, 0, 64, 64],
            compare: HostDepthCompare::Nearer,
            depth_write: true,
            extra_triangle_count: 0,
            extra_triangles: EMPTY_EXTRA_TRIANGLES,
            tile_binding_override: None,
            words: [0; HOST_WORDS],
        }
    }

    fn set_tile_word(
        words: &mut [u32; HOST_WORDS],
        tile: u32,
        bound: u32,
        format: u32,
        pixel_size: u32,
        lut_mode: u32,
    ) {
        let at = HOST_TILE_TABLE + ((tile & 7) as usize) * HOST_TILE_WORDS;
        words[at + TILE_WORD_BOUND] = bound;
        words[at + TILE_WORD_FORMAT] = format;
        words[at + TILE_WORD_PIXEL_SIZE] = pixel_size;
        words[at + TILE_WORD_LUT_MODE] = lut_mode;
    }

    #[test]
    fn needs_status_check_skips_sync_when_all_reachable_lod_tiles_are_bound() {
        let fixture = sample_fixture();
        let mut state = sample_state();
        // LOD_TILES with base=6, max_level=2 -> reachable tiles are 6, 7, 0 (mod 8).
        state.words[0] = HOST_FLAG_LOD_TILES | HOST_FLAG_TEXEL0 | HOST_FLAG_TEXEL1;
        state.words[1] = 6;
        state.words[2] = 2;
        set_tile_word(&mut state.words, 6, 1, 0, 2, 0);
        set_tile_word(&mut state.words, 7, 1, 0, 2, 0);
        set_tile_word(&mut state.words, 0, 1, 0, 2, 0);
        // Tile 1..=5 remain unbound, outside base..=base+max_level.
        let replay = HostReplay {
            fixtures: vec![fixture],
            states: vec![state],
        };
        assert!(
            !replay.needs_status_check(),
            "bound reachable mip range must skip sync status check"
        );

        // Turning on DETAIL extends reachable range to tile 1, which is unbound.
        let mut with_detail = state;
        with_detail.words[0] |= HOST_FLAG_DETAIL;
        let detail_replay = HostReplay {
            fixtures: vec![fixture],
            states: vec![with_detail],
        };
        assert!(
            detail_replay.needs_status_check(),
            "unbound detail mip tile must trigger sync status check"
        );

        // Unbinding tile 0 inside base..=base+max_level must trigger sync status check.
        let mut missing_mip = state;
        set_tile_word(&mut missing_mip.words, 0, 0, 0, 2, 0);
        let missing_replay = HostReplay {
            fixtures: vec![fixture],
            states: vec![missing_mip],
        };
        assert!(
            missing_replay.needs_status_check(),
            "unbound mip tile inside base..=base+max_level must trigger sync status check"
        );

        // Bilinear filter on unsupported 32-bit IA tile must trigger sync status check.
        let mut bilinear_bad = sample_state();
        bilinear_bad.words[0] = HOST_FLAG_TEXEL0;
        bilinear_bad.words[14] = HOST_TEX_FILTER_BILINEAR;
        let mut bad_fixture = fixture;
        bad_fixture.tile_binding.format = 3; // IA
        bad_fixture.tile_binding.pixel_size = 3; // 32-bit
        let bad_replay = HostReplay {
            fixtures: vec![bad_fixture],
            states: vec![bilinear_bad],
        };
        assert!(bad_replay.needs_status_check());
    }

    #[test]
    fn needs_status_check_catches_unbound_non_lod_texel0_and_texel1_in_mixed_replay() {
        let bound_fixture = sample_fixture();
        let mut bound_lod_state = sample_state();
        bound_lod_state.words[0] = HOST_FLAG_LOD_TILES | HOST_FLAG_TEXEL0;
        bound_lod_state.words[1] = 0;
        bound_lod_state.words[2] = 1;
        set_tile_word(&mut bound_lod_state.words, 0, 1, 0, 2, 0);
        set_tile_word(&mut bound_lod_state.words, 1, 1, 0, 2, 0);

        // Non-LOD TEXEL0 draw with Authentic/Nearest filter (words[14] = 0/1)
        // whose effective fixture tile is unbound even when the tile table has
        // tile 0 populated (e.g. widescreen wing draw with texturing disabled).
        let mut unbound_fixture = sample_fixture();
        unbound_fixture.tile_binding = TileBindingParams::unbound();
        let mut non_lod_tex0 = sample_state();
        non_lod_tex0.words[0] = HOST_FLAG_TEXEL0;
        set_tile_word(&mut non_lod_tex0.words, 0, 1, 0, 2, 0);

        for filter_code in [0u32, 1u32] {
            let mut state = non_lod_tex0;
            state.words[14] = filter_code;
            let mixed = HostReplay {
                fixtures: vec![bound_fixture, unbound_fixture],
                states: vec![bound_lod_state, state],
            };
            assert!(
                mixed.needs_status_check(),
                "unbound non-LOD TEXEL0 with filter={filter_code} must trigger sync status check"
            );
        }

        // Non-LOD TEXEL1 draw with unbound tile (base + 1) must also trigger sync check.
        let mut non_lod_tex1 = sample_state();
        non_lod_tex1.words[0] = HOST_FLAG_TEXEL0 | HOST_FLAG_TEXEL1;
        non_lod_tex1.words[1] = 2;
        set_tile_word(&mut non_lod_tex1.words, 2, 1, 0, 2, 0);
        set_tile_word(&mut non_lod_tex1.words, 3, 0, 0, 2, 0);
        let mixed_tex1 = HostReplay {
            fixtures: vec![bound_fixture, bound_fixture],
            states: vec![bound_lod_state, non_lod_tex1],
        };
        assert!(
            mixed_tex1.needs_status_check(),
            "unbound non-LOD TEXEL1 must trigger sync status check"
        );

        // Once both TEXEL0 and TEXEL1 are bound, mixed replay skips sync check.
        set_tile_word(&mut non_lod_tex1.words, 3, 1, 0, 2, 0);
        let all_bound = HostReplay {
            fixtures: vec![bound_fixture, bound_fixture],
            states: vec![bound_lod_state, non_lod_tex1],
        };
        assert!(!all_bound.needs_status_check());
    }

    #[test]
    fn can_batch_host_draws_merges_identical_3d_draws_and_separates_rects_and_state_changes() {
        let a = sample_fixture();
        let sa = sample_state();
        let mut b = sample_fixture();
        b.vertices[0].position = [10.0, 20.0, 0.25, 1.0];
        let sb = sample_state();
        assert!(
            can_batch_host_draws(&a, &sa, &b, &sb),
            "consecutive non-rect draws differing only in vertices must batch"
        );

        let mut rect = b;
        rect.is_rect = true;
        assert!(
            !can_batch_host_draws(&a, &sa, &rect, &sb),
            "is_rect draws must never merge across each other"
        );

        let mut diff_scissor = sb;
        diff_scissor.scissor = [0, 0, 32, 32];
        assert!(!can_batch_host_draws(&a, &sa, &b, &diff_scissor));

        let mut diff_compare = sb;
        diff_compare.compare = HostDepthCompare::Decal;
        assert!(!can_batch_host_draws(&a, &sa, &b, &diff_compare));

        let mut diff_tmem = b;
        diff_tmem.tmem.bytes[0] = 0x5a;
        assert!(!can_batch_host_draws(&a, &sa, &diff_tmem, &sb));

        let mut diff_words = sb;
        diff_words.words[0] = HOST_FLAG_TEXEL0;
        assert!(!can_batch_host_draws(&a, &sa, &b, &diff_words));
    }
}
