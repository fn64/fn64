//! Atomic HLE RDP execution bridge from [`LoweredDisplayList`] onto an isolated
//! [`crate::targets::rdp_raster::session::GpuRdpRasterSession`] (or
//! [`CpuRdpRasterBackend`] on adapterless hosts) with bounded task-local staging.
//!
//! Two-phase atomicity:
//! 1. **Validate & batch (pure, read-only):** fork the backend's durable
//!    [`RdpState`] and snapshot durable [`PhysicalTmemState`] into a task-local
//!    [`HlePhysicalTmemShadow`], decode all lowered RDP words (`FillRectangle`,
//!    `TextureRectangle`/`TextureRectangleFlip`, `RawTriangle`, TMEM loads, and
//!    combiner/color/depth registers) into strongly-typed [`RdpDrawBatch`] runs,
//!    and apply register/TMEM mutations only to the task-local forks. Any
//!    unsupported RDP command returns `Err(HleFallbackReason::..)` before
//!    touching guest RDRAM, durable RDP/TMEM state, or live GPU residency.
//! 2. **Speculatively execute into bounded shadow:** execute every run on an
//!    isolated raster session (never the live raw-DPC session) and store the
//!    resulting logical color and depth bytes in a bounded per-target shadow
//!    (`<= 16 MiB`). Only after EVERY run succeeds does the caller commit RDRAM
//!    writes, durable [`RdpState`], durable [`PhysicalTmemState`], hidden
//!    coverage, and overlapping live residency invalidations.

use fn64_render_ir::{PhysicalMemoryLayout, PhysicalRange};
use fn64_runtime::{RdramAddr, RdramView};

use crate::combiner::CombineParams;
use crate::raw_dpc::{
    texture_rectangle_vertices, triangle_word_count, RawTextureRectangle, RawTriangle,
    TriangleFlags,
};
use crate::state::{
    Color4, ColorImage, CycleType, FillColor, OtherMode, PrimColor, PrimDepth, RdpState,
    RdpStateDelta, SetConvertState, SetKeyGbState, SetKeyRState, ZImage,
};
use crate::targets::DepthCell;
use crate::targets::rdp_raster::cpu::CpuRdpRasterBackend;
use crate::targets::rdp_raster::session::{DepthAttachmentSeed, GpuRdpRasterSession};
use crate::targets::rdp_raster::{
    DepthSeed, RdpBatchDepthAttachment, RdpDrawBatch, RdpDrawCommand, RdpFillRectOp,
    RdpRasterBackend, RdpRasterError, RdpRawTriangleOp, RdpTexRectOp, RdpTriangleTexture,
    SurfaceSeed, TmemSnapshot, ZBufferKey,
};
use crate::targets::texrect::{clip_texrect_extent_for_cycle, TexrectDraw};
use crate::targets::{
    overlay_color_on_depth, unpack_fill_depth_bytes, ColorCoverageState, ColorTargetExtent,
    ColorTargetFormat, ColorTargetKey, ColorTargetRegistry, CombinerProgramCycles,
    HiddenCoveragePublication, PrimitiveClip, RdpScissorRect, RdramHiddenCoverage,
    TexrectBlendRegisters, TexrectShading, TexrectTileBinding, TriangleTargetExtent,
};
use crate::tmem::{
    decode_tmem_command_for_hle, project_tmem, HlePhysicalTmemShadow, PhysicalTmemState, TileIndex,
};
use crate::{Coverage, FillRectangle, ImageFormat, PixelSize, TextureFilter};

use super::provenance::{PendingHlePass, ProvenanceBatchJoiner};
use super::widescreen::{PendingWidescreenPass, WidescreenBatchJoiner};
use super::{HleFallbackReason, LoweredDisplayList};

/// Hard upper bound on task-local HLE staged framebuffer + depth bytes
/// (16 MiB, 2× maximum N64 Expansion Pak RDRAM), preventing unbounded
/// allocation under adversarial multi-target display lists.
pub(crate) const MAX_HLE_STAGED_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct StagedHleTargetWrite {
    pub(crate) key: ColorTargetKey,
    pub(crate) bytes: Vec<u8>,
    pub(crate) hidden_publication: HiddenCoveragePublication,
}

pub(crate) struct StagedHleDepthWrite {
    pub(crate) key: ZBufferKey,
    pub(crate) range: PhysicalRange,
    pub(crate) bytes: Vec<u8>,
    pub(crate) cells: Vec<DepthCell>,
}

/// Ordered task-local HLE write (color target or depth surface) preserving
/// exact program-order semantics by construction (no parallel Vecs or raw `seq`).
pub(crate) enum StagedHleWrite {
    Color(StagedHleTargetWrite),
    Depth(StagedHleDepthWrite),
}

impl StagedHleWrite {
    fn range(&self) -> PhysicalRange {
        match self {
            Self::Color(w) => w.key.range(),
            Self::Depth(w) => w.range,
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Color(w) => &w.bytes,
            Self::Depth(w) => &w.bytes,
        }
    }
}

pub(crate) struct CommittedHleExecution {
    pub(crate) rdp_state: RdpState,
    pub(crate) tmem_shadow: HlePhysicalTmemShadow,
    pub(crate) staged_writes: Vec<StagedHleWrite>,
    pub(crate) pending_provenance: Option<PendingHlePass>,
    pub(crate) pending_widescreen: Option<PendingWidescreenPass>,
}

struct TargetBatchRun {
    key: ColorTargetKey,
    z_key: Option<ZBufferKey>,
    batch: RdpDrawBatch,
}

fn decode_rdp_image_format_and_size(w0: u32) -> Option<(ImageFormat, PixelSize, ColorTargetFormat)> {
    let fmt = match (w0 >> 21) & 0x7 {
        0 => ImageFormat::Rgba,
        1 => ImageFormat::Yuv,
        2 => ImageFormat::ColorIndex,
        3 => ImageFormat::IntensityAlpha,
        4 => ImageFormat::Intensity,
        _ => return None,
    };
    let size = match (w0 >> 19) & 0x3 {
        0 => PixelSize::Bits4,
        1 => PixelSize::Bits8,
        2 => PixelSize::Bits16,
        3 => PixelSize::Bits32,
        _ => return None,
    };
    let target_fmt = ColorTargetFormat::try_from_rdp(fmt, size).ok()?;
    Some((fmt, size, target_fmt))
}

fn decode_scissor(w0: u32, w1: u32) -> RdpScissorRect {
    let field_mode = ((w1 >> 24) & 0x3) as u8;
    let ulx = ((w0 >> 12) & 0xfff) as u16;
    let uly = (w0 & 0xfff) as u16;
    let lrx = ((w1 >> 12) & 0xfff) as u16;
    let lry = (w1 & 0xfff) as u16;
    RdpScissorRect::from_wire_quarter_pixels(field_mode, ulx, uly, lrx, lry)
}

fn ranges_overlap(a: PhysicalRange, b: PhysicalRange) -> bool {
    let a_start = a.start().get();
    let a_end = a_start.saturating_add(a.len());
    let b_start = b.start().get();
    let b_end = b_start.saturating_add(b.len());
    a_start < b_end && b_start < a_end
}

fn key_from_color_image(
    ci: ColorImage,
    rows: u32,
    rdram_len: usize,
) -> Result<Option<ColorTargetKey>, HleFallbackReason> {
    let Ok(key) = ColorTargetKey::bind_color_image(ci, rows) else {
        return Ok(None);
    };
    if key.extent().height() != rows {
        return Err(HleFallbackReason::ColorTargetPastInstalledRdram {
            address: ci.address().get(),
        });
    }
    let range = key.range();
    let Some(end) = (range.start().get() as usize).checked_add(range.len() as usize) else {
        return Ok(None);
    };
    Ok((end <= rdram_len).then_some(key))
}

fn z_key_physical_range(z_key: ZBufferKey) -> Option<PhysicalRange> {
    let start = z_key.address().get();
    let end = start.checked_add(z_key.byte_len())?;
    z_key.address().layout().range(start, end).ok()
}

fn full_target_scissor(extent: ColorTargetExtent) -> RdpScissorRect {
    let lrx = u16::try_from(extent.width().saturating_mul(4)).unwrap_or(0xfff);
    let lry = u16::try_from(extent.height().saturating_mul(4)).unwrap_or(0xfff);
    RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, lrx, lry)
}

fn push_draw_command(
    runs: &mut Vec<(ColorTargetKey, Option<ZBufferKey>, Vec<RdpDrawCommand>)>,
    touched_ranges: &mut Vec<PhysicalRange>,
    key: ColorTargetKey,
    cmd_z_key: Option<ZBufferKey>,
    cmd: RdpDrawCommand,
) {
    touched_ranges.push(key.range());
    if let Some(zk) = cmd_z_key {
        if let Some(z_range) = z_key_physical_range(zk) {
            touched_ranges.push(z_range);
        }
    }
    if let Some((last_key, last_z_key, last_cmds)) = runs.last_mut() {
        let z_compatible = match (*last_z_key, cmd_z_key) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        if *last_key == key && z_compatible {
            if last_z_key.is_none() {
                *last_z_key = cmd_z_key;
            }
            last_cmds.push(cmd);
            return;
        }
    }
    runs.push((key, cmd_z_key, vec![cmd]));
}

/// Phase 1 (pure, read-only): validate and lower all raw RDP words into
/// strongly-typed per-target [`RdpDrawBatch`] runs while updating a forked
/// [`RdpState`] and task-local [`HlePhysicalTmemShadow`].
#[allow(clippy::type_complexity)]
fn build_hle_rdp_batches(
    lowered: &LoweredDisplayList,
    rdram: &[u8],
    durable_rdp_state: &RdpState,
    durable_tmem: &PhysicalTmemState,
    configured_extent: TriangleTargetExtent,
) -> Result<
    (
        Vec<TargetBatchRun>,
        RdpState,
        HlePhysicalTmemShadow,
        Option<PendingHlePass>,
        Option<PendingWidescreenPass>,
    ),
    HleFallbackReason,
> {
    let rdram_len = rdram.len();
    let words = lowered.rdp_words();
    if words.len() % 2 != 0 {
        return Err(HleFallbackReason::EmptyDisplayList);
    }
    let Ok(rdram_bytes_u32) = u32::try_from(rdram_len) else {
        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: 0 });
    };
    let Ok(layout) = PhysicalMemoryLayout::try_new(rdram_bytes_u32) else {
        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: 0 });
    };

    let mut working_state = durable_rdp_state.fork_for_decode();
    let mut working_tmem_state = working_state.tmem().clone();
    let mut working_physical_tmem = durable_tmem.snapshot_for_hle();
    let mut cached_tmem_snapshot: Option<TmemSnapshot> = None;

    let mut current_key: Option<ColorTargetKey> = match working_state.color_image() {
        Some(ci) => key_from_color_image(
            ci,
            working_state.target_rows().rows(ci, configured_extent.height),
            rdram_len,
        )?,
        None => None,
    };
    let mut current_scissor: Option<RdpScissorRect> = working_state.scissor();
    let mut current_other_mode = working_state.other_mode();
    let mut current_fill_color: Option<FillColor> = working_state.fill_color();

    let mut runs: Vec<(ColorTargetKey, Option<ZBufferKey>, Vec<RdpDrawCommand>)> = Vec::new();
    let mut touched_write_ranges: Vec<PhysicalRange> = Vec::new();
    let mut prov_joiner = lowered.provenance().map(ProvenanceBatchJoiner::new);
    let mut ws_joiner = lowered
        .widescreen()
        .map(|ws| WidescreenBatchJoiner::new(ws, configured_extent.height, true));

    let rdram_view = RdramView::from_storage(rdram);

    let mut idx = 0usize;
    while idx < words.len() {
        let cmd_start = idx;
        if let Some(ws) = ws_joiner.as_mut() {
            ws.flush_zero_word_triangles_at(
                cmd_start,
                current_key,
                &working_state,
                &working_physical_tmem,
                current_scissor,
            );
        }
        let w0 = words[idx];
        let w1 = words[idx + 1];
        idx += 2;
        let opcode = ((w0 >> 24) & 0x3f) as u8;

        match opcode {
            // RawTriangle (0x08..=0x0f): Non-shaded, Shaded, Textured, Shaded+Textured, ±Z
            0x08..=0x0f => {
                let flags = TriangleFlags::from_opcode(opcode);
                let total_u32_words = (triangle_word_count(flags) as usize) * 2;
                let cmd_end = cmd_start.saturating_add(total_u32_words);
                if cmd_end > words.len() {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                idx = cmd_end;

                let Some(key) = current_key else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                if current_other_mode.combine_key() {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                if current_other_mode.texture_filter() == TextureFilter::Average {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                let Ok(triangle) = RawTriangle::decode_u32_words(opcode, &words[cmd_start..cmd_end])
                else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };

                let wants_depth = current_other_mode.depth_compare_enabled()
                    || current_other_mode.depth_update_enabled();
                let cmd_z_key = if wants_depth {
                    let Some(z_img) = working_state.z_image() else {
                        return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                    };
                    if current_other_mode.compares_interpenetrating_depth() {
                        return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                    }
                    let Ok(zk) = ZBufferKey::try_new(z_img.address(), key.extent()) else {
                        return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                    };
                    let Some(z_end) = (zk.address().get() as usize)
                        .checked_add(zk.byte_len() as usize)
                    else {
                        return Err(HleFallbackReason::DisplayListOutOfBounds {
                            pc: zk.address().get(),
                        });
                    };
                    if z_end > rdram_len {
                        return Err(HleFallbackReason::DisplayListOutOfBounds {
                            pc: zk.address().get(),
                        });
                    }
                    Some(zk)
                } else {
                    None
                };

                let combine = working_state.combine();
                let shading = TexrectShading::new(
                    combine,
                    working_state.env_color(),
                    working_state.prim_color(),
                );
                let texture = if triangle.flags().textured() {
                    let tile_state = working_tmem_state.tile(triangle.tile());
                    match (tile_state.descriptor(), tile_state.size()) {
                        (Some(desc), Some(size)) => {
                            let snap = cached_tmem_snapshot
                                .get_or_insert_with(|| {
                                    TmemSnapshot::new(project_tmem(&working_physical_tmem))
                                })
                                .clone();
                            Some(RdpTriangleTexture::new(
                                TexrectTileBinding::new(desc, size),
                                snap,
                                current_other_mode,
                            ))
                        }
                        _ => {
                            let cycles = match current_other_mode.cycle_type() {
                                CycleType::OneCycle => Some(CombinerProgramCycles::OnlySecondSlice),
                                CycleType::TwoCycle => Some(CombinerProgramCycles::BothSlices),
                                _ => None,
                            };
                            let ignores_tex = cycles.is_some_and(|c| {
                                shading
                                    .validate_combiner_program_for(c, false)
                                    .is_ok()
                            });
                            if ignores_tex {
                                None
                            } else {
                                return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                            }
                        }
                    }
                } else {
                    None
                };

                if current_other_mode.combine_key() {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                let blend_registers = TexrectBlendRegisters::new(
                    working_state.blend_color(),
                    working_state.fog_color(),
                );
                let scissor =
                    current_scissor.unwrap_or_else(|| full_target_scissor(key.extent()));
                let Ok(maybe_op) = RdpRawTriangleOp::try_new(
                    key,
                    current_other_mode,
                    triangle,
                    shading,
                    blend_registers,
                    texture,
                    working_state.prim_depth(),
                    scissor,
                ) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                // Empty / fully scissored-away RDP primitives are valid 0-pixel draws.
                let Some(op) = maybe_op else {
                    if let Some(joiner) = prov_joiner.as_mut() {
                        joiner.on_raw_triangle(
                            cmd_start,
                            cmd_end,
                            key,
                            cmd_z_key,
                            &triangle,
                            &working_state,
                            &working_physical_tmem,
                            scissor,
                            true,
                        );
                    }
                    if let Some(ws) = ws_joiner.as_mut() {
                        ws.on_raw_triangle(
                            cmd_start,
                            cmd_end,
                            key,
                            cmd_z_key,
                            &triangle,
                            &working_state,
                            &working_physical_tmem,
                            scissor,
                            true,
                        );
                    }
                    continue;
                };
                if let Some(joiner) = prov_joiner.as_mut() {
                    joiner.on_raw_triangle(
                        cmd_start,
                        cmd_end,
                        key,
                        cmd_z_key,
                        &triangle,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
                if let Some(ws) = ws_joiner.as_mut() {
                    ws.on_raw_triangle(
                        cmd_start,
                        cmd_end,
                        key,
                        cmd_z_key,
                        &triangle,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
                push_draw_command(
                    &mut runs,
                    &mut touched_write_ranges,
                    key,
                    cmd_z_key,
                    RdpDrawCommand::RawTriangle(op),
                );
            }
            // TextureRectangle (0x24) & TextureRectangleFlip (0x25)
            0x24 | 0x25 => {
                if idx + 2 > words.len() {
                    return Err(HleFallbackReason::MalformedTexRectContinuation);
                }
                let w2 = words[idx];
                let w3 = words[idx + 1];
                idx += 2;

                let Some(key) = current_key else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                if current_other_mode.combine_key() {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                let mut raw_bytes = [0u8; 16];
                raw_bytes[0..4].copy_from_slice(&w0.to_be_bytes());
                raw_bytes[4..8].copy_from_slice(&w1.to_be_bytes());
                raw_bytes[8..12].copy_from_slice(&w2.to_be_bytes());
                raw_bytes[12..16].copy_from_slice(&w3.to_be_bytes());

                let Ok(raw_rect) = RawTextureRectangle::decode(opcode, &raw_bytes) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                let cycle_type = current_other_mode.cycle_type();
                if cycle_type != CycleType::Copy
                    && [
                        raw_rect.ulx(),
                        raw_rect.uly(),
                        raw_rect.lrx(),
                        raw_rect.lry(),
                    ]
                    .iter()
                    .any(|coord| coord & 0x3 != 0)
                {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                // Empty / reversed wire rectangles are valid 0-pixel draws.
                let Some(vertices) = texture_rectangle_vertices(raw_rect, cycle_type) else {
                    continue;
                };
                let viewport = vertices.viewport;
                if viewport.right <= viewport.left || viewport.bottom <= viewport.top {
                    continue;
                }
                let Ok(mut draw) = TexrectDraw::try_from_viewport_and_texcoords(
                    viewport,
                    vertices.vertex(0).texcoord(),
                    vertices.vertex(2).texcoord(),
                ) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                draw = draw.with_wire_gradients(
                    raw_rect.dsdx(),
                    raw_rect.dtdy(),
                    cycle_type == CycleType::Copy,
                );
                if raw_rect.flip() {
                    draw = draw.with_flipped_axes();
                }

                let scissor =
                    current_scissor.unwrap_or_else(|| full_target_scissor(key.extent()));
                if matches!(
                    clip_texrect_extent_for_cycle(
                        draw,
                        Some(scissor),
                        key.extent().width(),
                        key.extent().height(),
                        cycle_type,
                    ),
                    PrimitiveClip::Empty
                ) {
                    if let Some(joiner) = prov_joiner.as_mut() {
                        joiner.on_texrect(
                            key,
                            &raw_rect,
                            &working_state,
                            &working_physical_tmem,
                            scissor,
                            true,
                        );
                    }
                    if let Some(ws) = ws_joiner.as_mut() {
                        ws.on_texrect(
                            key,
                            &raw_rect,
                            &working_state,
                            &working_physical_tmem,
                            scissor,
                            true,
                        );
                    }
                    continue;
                }

                let Ok(tile_idx) = TileIndex::try_new(raw_rect.tile()) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                let tile_state = working_tmem_state.tile(tile_idx);
                let tile = match (tile_state.descriptor(), tile_state.size()) {
                    (Some(desc), Some(size)) => Some(TexrectTileBinding::new(desc, size)),
                    _ => None,
                };

                let tile1_idx = TileIndex::try_new((raw_rect.tile() + 1) & 7)
                    .expect("masked 3-bit tile index is always valid");
                let tile1_state = working_tmem_state.tile(tile1_idx);
                let tile1 = match (tile1_state.descriptor(), tile1_state.size()) {
                    (Some(d1), Some(s1)) => Some(TexrectTileBinding::new(d1, s1)),
                    _ => None,
                };

                let tmem_snap = cached_tmem_snapshot
                    .get_or_insert_with(|| TmemSnapshot::new(project_tmem(&working_physical_tmem)))
                    .clone();
                let combine = working_state.combine();
                let shading = TexrectShading::new(
                    combine,
                    working_state.env_color(),
                    working_state.prim_color(),
                );
                if current_other_mode.combine_key() {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                let blend_registers = TexrectBlendRegisters::new(
                    working_state.blend_color(),
                    working_state.fog_color(),
                );
                let Ok(op) = RdpTexRectOp::try_new(
                    current_other_mode,
                    draw,
                    crate::targets::TexrectTileBindings::new(tile, tile1),
                    tmem_snap,
                    current_other_mode.texture_lut_mode(),
                    shading,
                    blend_registers,
                    Some(scissor),
                ) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                if let Some(joiner) = prov_joiner.as_mut() {
                    joiner.on_texrect(
                        key,
                        &raw_rect,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
                if let Some(ws) = ws_joiner.as_mut() {
                    ws.on_texrect(
                        key,
                        &raw_rect,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
                push_draw_command(
                    &mut runs,
                    &mut touched_write_ranges,
                    key,
                    None,
                    RdpDrawCommand::TexRect(op),
                );
            }
            // LoadSync (0x26), LoadTlut (0x30), SetTileSize (0x32), LoadBlock (0x33),
            // LoadTile (0x34), SetTile (0x35), SetTextureImage (0x3d)
            0x26 | 0x30 | 0x32 | 0x33 | 0x34 | 0x35 | 0x3d => {
                let Ok(maybe_load) = decode_tmem_command_for_hle(
                    opcode,
                    w0,
                    w1,
                    layout,
                    &mut working_tmem_state,
                ) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                let mut delta = RdpStateDelta::default();
                delta.set_tmem(working_tmem_state.clone());
                working_state.apply(&delta);
                if matches!(opcode, 0x30 | 0x32 | 0x34 | 0x35) {
                    if let Some(ws) = ws_joiner.as_mut() {
                        ws.invalidate_tiles_cache();
                    }
                }

                if let Some(load) = maybe_load {
                    // Decline cleanly to LLE if a TMEM load reads from a range
                    // written earlier in the same HLE task (intra-task RTT).
                    if load.source_ranges.iter().any(|src| {
                        touched_write_ranges
                            .iter()
                            .any(|written| ranges_overlap(*src, *written))
                    }) {
                        if let Some(joiner) = prov_joiner.as_mut() {
                            joiner.note_tmem_feedback();
                        }
                        return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                    }
                    working_physical_tmem
                        .apply_load(&load, |addr, dst| {
                            let start = addr as usize;
                            let Some(end) = start.checked_add(dst.len()) else {
                                return false;
                            };
                            if end > rdram_len {
                                return false;
                            }
                            rdram_view.copy_logical_bytes(RdramAddr::from_offset(addr), dst);
                            true
                        })
                        .map_err(|_| HleFallbackReason::UnsupportedRdpOpcode { opcode })?;
                    cached_tmem_snapshot = None;
                    if let Some(joiner) = prov_joiner.as_mut() {
                        joiner.invalidate_tmem_cache();
                    }
                    if let Some(ws) = ws_joiner.as_mut() {
                        ws.invalidate_tmem_cache();
                    }
                }
            }
            // SyncPipe (0x27), SyncTile (0x28), SyncFull (0x29)
            0x27..=0x29 => {}
            // SetKeyGB (0x2a), SetKeyR (0x2b), SetConvert (0x2c) — state latches matching raw_dpc.
            0x2a => {
                let mut delta = RdpStateDelta::default();
                delta.set_key_gb(SetKeyGbState::from_wire(w0, w1));
                working_state.apply(&delta);
            }
            0x2b => {
                let mut delta = RdpStateDelta::default();
                delta.set_key_r(SetKeyRState::from_wire(w1));
                working_state.apply(&delta);
            }
            0x2c => {
                let mut delta = RdpStateDelta::default();
                delta.set_convert(SetConvertState::from_wire(w0, w1));
                working_state.apply(&delta);
            }
            // SetScissor (0x2d)
            0x2d => {
                let scissor = decode_scissor(w0, w1);
                current_scissor = Some(scissor);
                let mut delta = RdpStateDelta::default();
                delta.set_scissor(scissor);
                working_state.apply(&delta);
            }
            // SetPrimDepth (0x2e)
            0x2e => {
                let mut delta = RdpStateDelta::default();
                delta.set_prim_depth(PrimDepth::from_wire(w1));
                working_state.apply(&delta);
            }
            // SetOtherMode (0x2f)
            0x2f => {
                let mode = OtherMode::from_wire(w0 & 0x00ff_ffff, w1);
                current_other_mode = mode;
                let mut delta = RdpStateDelta::default();
                delta.set_other_mode(mode);
                working_state.apply(&delta);
            }
            // FillRectangle (0x36)
            0x36 => {
                let Some(key) = current_key else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                if current_other_mode.combine_key() {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                let Some(fill_color) = current_fill_color else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                let lrx_q = ((w0 >> 12) & 0xfff) as u16;
                let lry_q = (w0 & 0xfff) as u16;
                let ulx_q = ((w1 >> 12) & 0xfff) as u16;
                let uly_q = (w1 & 0xfff) as u16;
                let Some(scissor) = current_scissor else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                let fill = FillRectangle::from_wire_fields(ulx_q, uly_q, lrx_q, lry_q);
                let Ok(maybe_op) = RdpFillRectOp::try_new(
                    key,
                    current_other_mode,
                    fill_color,
                    fill,
                    scissor,
                ) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                // Empty / fully scissored-away RDP primitives are valid 0-pixel draws.
                let Some(op) = maybe_op else {
                    if let Some(joiner) = prov_joiner.as_mut() {
                        joiner.on_fill_rect(key, current_other_mode, fill_color, fill, scissor, true);
                    }
                    if let Some(ws) = ws_joiner.as_mut() {
                        ws.on_fill_rect(
                            key,
                            current_other_mode,
                            Some(fill_color),
                            fill,
                            &working_state,
                            &working_physical_tmem,
                            scissor,
                            true,
                        );
                    }
                    continue;
                };
                if let Some(joiner) = prov_joiner.as_mut() {
                    joiner.on_fill_rect(key, current_other_mode, fill_color, fill, scissor, false);
                }
                if let Some(ws) = ws_joiner.as_mut() {
                    ws.on_fill_rect(
                        key,
                        current_other_mode,
                        Some(fill_color),
                        fill,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
                push_draw_command(
                    &mut runs,
                    &mut touched_write_ranges,
                    key,
                    None,
                    RdpDrawCommand::FillRect(op),
                );
            }
            // SetFillColor (0x37)
            0x37 => {
                let fill_color = FillColor::from_wire(w1);
                current_fill_color = Some(fill_color);
                let mut delta = RdpStateDelta::default();
                delta.set_fill_color(fill_color);
                working_state.apply(&delta);
            }
            // SetFogColor (0x38)
            0x38 => {
                let mut delta = RdpStateDelta::default();
                delta.set_fog_color(Color4::from_wire(w1));
                working_state.apply(&delta);
            }
            // SetBlendColor (0x39)
            0x39 => {
                let mut delta = RdpStateDelta::default();
                delta.set_blend_color(Color4::from_wire(w1));
                working_state.apply(&delta);
            }
            // SetPrimColor (0x3a)
            0x3a => {
                let mut delta = RdpStateDelta::default();
                delta.set_prim_color(PrimColor::from_wire(w0, w1));
                working_state.apply(&delta);
            }
            // SetEnvColor (0x3b)
            0x3b => {
                let mut delta = RdpStateDelta::default();
                delta.set_env_color(Color4::from_wire(w1));
                working_state.apply(&delta);
            }
            // SetCombine (0x3c)
            0x3c => {
                let mut delta = RdpStateDelta::default();
                delta.set_combine(CombineParams::from_wire(w0, w1));
                working_state.apply(&delta);
            }
            // SetZImage (0x3e)
            0x3e => {
                let Ok(addr) = layout.address(w1 & 0x00ff_ffff) else {
                    return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                };
                let mut delta = RdpStateDelta::default();
                delta.set_z_image(ZImage::from_wire(addr));
                working_state.apply(&delta);
            }
            // SetColorImage (0x3f) -- matches raw_dpc/mod.rs: 10-bit width + 8-byte alignment + installed layout.
            0x3f => {
                let width = u32::from(fn64_render::raw_rdp_image_width(w0));
                let Some((fmt, size, target_fmt)) = decode_rdp_image_format_and_size(w0) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                let raw_addr = w1 & 0x00ff_ffff;
                if !raw_addr.is_multiple_of(8) {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                let Ok(addr) = layout.address(raw_addr) else {
                    return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                };
                let image = ColorImage::from_wire(fmt, size, width, addr);
                let rows = working_state.target_rows().rows(image, configured_extent.height);
                let Ok(key) = ColorTargetKey::bind_color_image(image, rows) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                debug_assert_eq!(key.format(), target_fmt);
                if key.extent().height() != rows {
                    return Err(HleFallbackReason::ColorTargetPastInstalledRdram {
                        address: raw_addr,
                    });
                }
                let range = key.range();
                let Some(end) = (range.start().get() as usize).checked_add(range.len() as usize)
                else {
                    return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                };
                if end > rdram_len {
                    return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                }
                current_key = Some(key);
                let mut delta = RdpStateDelta::default();
                delta.set_color_image(image);
                working_state.apply(&delta);
            }
            // Any other RDP command declines atomically before any RDRAM or GPU state is mutated.
            _ => {
                return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
            }
        }
    }

    if let Some(ws) = ws_joiner.as_mut() {
        ws.flush_zero_word_triangles_at(
            words.len(),
            current_key,
            &working_state,
            &working_physical_tmem,
            current_scissor,
        );
    }

    let mut batches = Vec::with_capacity(runs.len());
    for (key, z_key, cmds) in runs {
        let batch = RdpDrawBatch::try_new(key, cmds)
            .map_err(|_| HleFallbackReason::RasterExecutionRejected)?;
        batches.push(TargetBatchRun { key, z_key, batch });
    }
    let pending_provenance = prov_joiner
        .and_then(|joiner| joiner.finish(lowered.active_3d_matrix_count(), batches.len()));
    let pending_widescreen = ws_joiner.and_then(WidescreenBatchJoiner::finish);
    Ok((
        batches,
        working_state,
        working_physical_tmem,
        pending_provenance,
        pending_widescreen,
    ))
}

fn seed_coverage_from_visible_bits(key: ColorTargetKey, bytes: &[u8]) -> ColorCoverageState {
    let mut cov = ColorCoverageState::unknown(key.extent());
    match key.format() {
        ColorTargetFormat::Index8 => {
            for idx in 0..bytes.len() {
                cov.set_exact(idx, Coverage::FULL);
            }
        }
        ColorTargetFormat::Rgba16 => {
            for (idx, px) in bytes.chunks_exact(2).enumerate() {
                let half = u16::from_be_bytes([px[0], px[1]]);
                let c = if (half & 1) != 0 {
                    Coverage::FULL
                } else {
                    Coverage::from_stored(0)
                };
                cov.set_exact(idx, c);
            }
        }
        ColorTargetFormat::Rgba32 => {
            for (idx, px) in bytes.chunks_exact(4).enumerate() {
                cov.set_exact(idx, Coverage::from_stored(px[3] >> 5));
            }
        }
    }
    cov
}

/// Reads logical RDRAM bytes for `range`, overlaying any earlier staged HLE
/// writes from the same task in exact execution order so intra-task coherence
/// holds without mutating guest `rdram` before atomic commit.
fn read_range_with_staged_overlay(
    rdram: &[u8],
    staged: &[StagedHleWrite],
    range: PhysicalRange,
    out: &mut Vec<u8>,
) {
    let dst_start = range.start().get() as usize;
    let dst_len = range.len() as usize;
    let dst_end = dst_start + dst_len;

    out.resize(dst_len, 0);
    RdramView::from_storage(rdram)
        .copy_logical_bytes(RdramAddr::from_offset(range.start().get()), out);

    for prior in staged {
        let prior_range = prior.range();
        let src_start = prior_range.start().get() as usize;
        let src_end = src_start + prior_range.len() as usize;
        let ov_start = dst_start.max(src_start);
        let ov_end = dst_end.min(src_end);
        if ov_start < ov_end {
            let len = ov_end - ov_start;
            out[ov_start - dst_start..ov_start - dst_start + len]
                .copy_from_slice(&prior.bytes()[ov_start - src_start..ov_start - src_start + len]);
        }
    }
}

/// Seeds depth cells for `z_key` using the same priority chain as raw-DPC
/// (`ColorTargetRegistry::depth_surface` -> matching resident RGBA16 target ->
/// RDRAM bytes), then overlays any prior in-task staged color or depth writes
/// in exact program order.
fn seed_hle_depth_cells(
    rdram: &[u8],
    color_targets: Option<&ColorTargetRegistry>,
    staged: &[StagedHleWrite],
    z_key: ZBufferKey,
    z_range: PhysicalRange,
) -> Vec<DepthCell> {
    let addr = z_key.address().get();
    let extent = z_key.extent();
    let mut cells = if let Some(registry) = color_targets {
        if let Some(durable) = registry.depth_surface(addr, extent) {
            durable.to_vec()
        } else if let Some(resident_bytes) = registry.residents().iter().find_map(|r| {
            (r.key().address().get() == addr
                && r.key().format() == ColorTargetFormat::Rgba16
                && r.key().extent() == extent)
                .then(|| r.try_device_bytes())
                .flatten()
        }) {
            unpack_fill_depth_bytes(resident_bytes.device_bytes())
        } else {
            let mut raw = vec![0u8; z_range.len() as usize];
            RdramView::from_storage(rdram)
                .copy_logical_bytes(RdramAddr::from_offset(addr), &mut raw);
            unpack_fill_depth_bytes(&raw)
        }
    } else {
        let mut raw = vec![0u8; z_range.len() as usize];
        RdramView::from_storage(rdram).copy_logical_bytes(RdramAddr::from_offset(addr), &mut raw);
        unpack_fill_depth_bytes(&raw)
    };

    let dst_start = z_range.start().get() as usize;
    let dst_end = dst_start + z_range.len() as usize;
    for prior in staged {
        match prior {
            StagedHleWrite::Depth(d) if d.key == z_key => {
                cells.copy_from_slice(&d.cells);
            }
            other => {
                let prior_range = other.range();
                let src_start = prior_range.start().get() as usize;
                let src_end = src_start + prior_range.len() as usize;
                let ov_start = dst_start.max(src_start);
                let ov_end = dst_end.min(src_end);
                if ov_start < ov_end {
                    let slice = &other.bytes()[ov_start - src_start..ov_end - src_start];
                    overlay_color_on_depth(&mut cells, addr, ov_start as u32, slice);
                }
            }
        }
    }
    cells
}

/// Executes a [`LoweredDisplayList`] atomically into a bounded task-local
/// shadow using an isolated `hle_gpu_session` (never the live raw-DPC session).
///
/// On `Err(_)`, guest `rdram`, durable `RdpState`, durable `PhysicalTmemState`,
/// `ColorTargetRegistry`, and live `rdp_raster_session` are guaranteed 100%
/// untouched.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_lowered_display_list_inner(
    lowered: &LoweredDisplayList,
    rdram: &[u8],
    durable_rdp_state: &RdpState,
    durable_tmem: &PhysicalTmemState,
    color_targets: Option<&ColorTargetRegistry>,
    configured_extent: TriangleTargetExtent,
    mut hle_gpu_session: Option<&mut GpuRdpRasterSession>,
    fail_on_run_index: Option<usize>,
    max_staged_bytes: usize,
) -> Result<CommittedHleExecution, HleFallbackReason> {
    let (runs, working_rdp_state, working_tmem_shadow, pending_provenance, pending_widescreen) =
        build_hle_rdp_batches(
            lowered,
            rdram,
            durable_rdp_state,
            durable_tmem,
            configured_extent,
        )?;

    let hidden_coverage = color_targets.map(|registry| registry.hidden_coverage_ref());
    let mut staged_writes: Vec<StagedHleWrite> = Vec::new();
    let mut staged_bytes_total: usize = 0;

    // Task-local hidden-coverage snapshot updated as each staged run finishes,
    // preserving exact RGBA16/RGBA32 hidden bits across overlapping same-format
    // AND mixed-format runs without mutating the durable registry until commit.
    let mut task_hidden_coverage: Option<RdramHiddenCoverage> = if runs.len() > 1 {
        Some(
            hidden_coverage
                .cloned()
                .unwrap_or_else(|| RdramHiddenCoverage::new(runs[0].key.address().layout())),
        )
    } else {
        None
    };

    for (run_idx, run) in runs.into_iter().enumerate() {
        if fail_on_run_index == Some(run_idx) {
            return Err(HleFallbackReason::RasterExecutionRejected);
        }

        let key = run.key;
        let byte_len = key.range().len() as usize;

        // Validate Z-buffer physical range eagerly (never silently skip Z staging).
        let z_binding = match run.z_key {
            Some(zk) => {
                let Some(zr) = z_key_physical_range(zk) else {
                    return Err(HleFallbackReason::DisplayListOutOfBounds {
                        pc: zk.address().get(),
                    });
                };
                Some((zk, zr))
            }
            None => None,
        };

        // Check bounded staging memory before allocating/executing.
        let existing_color_pos = staged_writes
            .iter()
            .position(|w| matches!(w, StagedHleWrite::Color(c) if c.key == key));
        let mut projected_total = staged_bytes_total;
        if existing_color_pos.is_none() {
            projected_total = projected_total.saturating_add(byte_len);
        }
        let existing_z_pos = z_binding.and_then(|(zk, _)| {
            staged_writes
                .iter()
                .position(|w| matches!(w, StagedHleWrite::Depth(d) if d.key == zk))
        });
        if let Some((zk, _)) = z_binding {
            if existing_z_pos.is_none() {
                projected_total = projected_total.saturating_add(zk.byte_len() as usize);
            }
        }
        if projected_total > max_staged_bytes {
            return Err(HleFallbackReason::StagingBudgetExceeded);
        }

        let mut seed_bytes = Vec::new();
        read_range_with_staged_overlay(rdram, &staged_writes, key.range(), &mut seed_bytes);
        let seed_cov = match task_hidden_coverage.as_ref().or(hidden_coverage) {
            Some(hidden) => hidden.project(key, &seed_bytes),
            None => seed_coverage_from_visible_bits(key, &seed_bytes),
        };
        let make_seed = || SurfaceSeed::Existing {
            bytes: &seed_bytes,
            coverage: &seed_cov,
        };

        let z_seed_cells = match z_binding {
            Some((zk, zr)) => seed_hle_depth_cells(rdram, color_targets, &staged_writes, zk, zr),
            None => Vec::new(),
        };

        let pack_depth_cells = |cells: &[DepthCell]| -> Vec<u8> {
            let mut out = Vec::with_capacity(cells.len() * 2);
            for cell in cells {
                out.extend_from_slice(&cell.visible_bytes());
            }
            out
        };

        type RasterRunOutput = (Vec<u8>, ColorCoverageState, Option<(Vec<u8>, Vec<DepthCell>)>);
        let run_on_cpu = |seed: SurfaceSeed<'_>| -> Result<RasterRunOutput, HleFallbackReason> {
            let mut cpu = CpuRdpRasterBackend::new();
            let mut surf = cpu
                .create_surface(key, seed)
                .map_err(|_| HleFallbackReason::RasterExecutionRejected)?;
            let mut z_handle = match z_binding {
                Some((zk, _)) => Some(
                    cpu.create_z_buffer(zk, DepthSeed::ExistingCells(&z_seed_cells))
                        .map_err(|_| HleFallbackReason::RasterExecutionRejected)?,
                ),
                None => None,
            };
            let depth_attach = match z_handle.as_mut() {
                Some(zh) => RdpBatchDepthAttachment::Bound(zh),
                None => RdpBatchDepthAttachment::None,
            };
            let fences = cpu
                .submit_batch(&mut surf, depth_attach, &run.batch)
                .map_err(|_| HleFallbackReason::RasterExecutionRejected)?;
            let color_rb = cpu
                .readback_surface(&surf, fences.color_fence())
                .map_err(|_| HleFallbackReason::RasterExecutionRejected)?;
            let z_rb = match (z_handle.as_ref(), fences.depth_fence()) {
                (Some(zh), Some(df)) => {
                    let z = cpu
                        .readback_z_buffer(zh, df)
                        .map_err(|_| HleFallbackReason::RasterExecutionRejected)?;
                    let packed = pack_depth_cells(&z.cells);
                    Some((packed, z.cells))
                }
                (None, Some(_)) => {
                    return Err(HleFallbackReason::RasterExecutionRejected);
                }
                (_, None) => None,
            };
            Ok((color_rb.bytes, color_rb.coverage, z_rb))
        };

        let (result_bytes, result_coverage, result_depth) =
            if let Some(session) = hle_gpu_session.as_deref_mut() {
                session.invalidate(key);
                session.invalidate_z_overlapping_range_except(key.range(), None);
                if let Some((zk, _)) = z_binding {
                    session.invalidate_z(zk);
                }
                let depth_seed = match z_binding {
                    Some((zk, _)) => DepthAttachmentSeed::Bound {
                        key: zk,
                        seed_if_missing: DepthSeed::ExistingCells(&z_seed_cells),
                    },
                    None => DepthAttachmentSeed::None,
                };
                let gpu_attempt = session.submit_batch(make_seed(), depth_seed, &run.batch);
                let res = match gpu_attempt {
                    Ok(fences) => {
                        let rb = session
                            .materialize_lazy(key)
                            .ok()
                            .flatten()
                            .ok_or(HleFallbackReason::RasterExecutionRejected);
                        rb.and_then(|rb| {
                            let z_rb = match (z_binding, fences.depth_fence()) {
                                (Some((zk, _)), Some(_)) => {
                                    let z = session
                                        .materialize_z_lazy(zk)
                                        .ok()
                                        .flatten()
                                        .ok_or(HleFallbackReason::RasterExecutionRejected)?;
                                    let packed = pack_depth_cells(&z.cells);
                                    Some((packed, z.cells))
                                }
                                (None, Some(_)) => {
                                    return Err(HleFallbackReason::RasterExecutionRejected);
                                }
                                (_, None) => None,
                            };
                            Ok(Some((rb.bytes, rb.coverage, z_rb)))
                        })
                    }
                    Err(RdpRasterError::GpuUnsupported(_)) => Ok(None),
                    Err(_) => Err(HleFallbackReason::RasterExecutionRejected),
                };
                // Always evict from the isolated HLE session so each run starts clean.
                session.invalidate(key);
                if let Some((zk, _)) = z_binding {
                    session.invalidate_z(zk);
                }
                match res? {
                    Some(gpu_out) => gpu_out,
                    None => run_on_cpu(make_seed())?,
                }
            } else {
                run_on_cpu(make_seed())?
            };

        let hidden_publication =
            HiddenCoveragePublication::try_new(key, &result_bytes, &result_coverage)
                .map_err(|_| HleFallbackReason::RasterExecutionRejected)?;
        if let Some(local_hidden) = task_hidden_coverage.as_mut() {
            hidden_publication.apply_ref(local_hidden);
        }

        let color_entry = StagedHleWrite::Color(StagedHleTargetWrite {
            key,
            bytes: result_bytes,
            hidden_publication,
        });

        // Keep execution-order semantics for distinct overlapping keys while
        // updating identical keys in place so alternating A<->B<->A targets stay
        // bounded to O(unique touched keys).
        if let Some(pos) = staged_writes
            .iter()
            .position(|w| matches!(w, StagedHleWrite::Color(c) if c.key == key))
        {
            let _ = staged_writes.remove(pos);
            staged_writes.push(color_entry);
        } else {
            staged_bytes_total = staged_bytes_total.saturating_add(byte_len);
            staged_writes.push(color_entry);
        }

        if let Some((z_bytes, z_cells)) = result_depth {
            let (zk, zr) = z_binding.ok_or(HleFallbackReason::RasterExecutionRejected)?;
            let z_entry = StagedHleWrite::Depth(StagedHleDepthWrite {
                key: zk,
                range: zr,
                bytes: z_bytes,
                cells: z_cells,
            });
            if let Some(pos) = staged_writes
                .iter()
                .position(|w| matches!(w, StagedHleWrite::Depth(d) if d.key == zk))
            {
                let _ = staged_writes.remove(pos);
                staged_writes.push(z_entry);
            } else {
                staged_bytes_total = staged_bytes_total.saturating_add(zk.byte_len() as usize);
                staged_writes.push(z_entry);
            }
        }
    }

    Ok(CommittedHleExecution {
        rdp_state: working_rdp_state,
        tmem_shadow: working_tmem_shadow,
        staged_writes,
        pending_provenance,
        pending_widescreen,
    })
}

/// Pure, read-only Phase-1 extraction of Presentation-only provenance and
/// widescreen replay passes from a [`LoweredDisplayList`] without executing
/// any guest-visible CPU/GPU rasterization or mutating guest RDRAM, durable
/// [`RdpState`], or durable [`PhysicalTmemState`].
pub(crate) fn extract_presentation_passes_readonly(
    lowered: &LoweredDisplayList,
    rdram: &[u8],
    durable_rdp_state: &RdpState,
    durable_tmem: &PhysicalTmemState,
    configured_extent: TriangleTargetExtent,
) -> Result<(Option<PendingHlePass>, Option<PendingWidescreenPass>), HleFallbackReason> {
    let rdram_len = rdram.len();
    let words = lowered.rdp_words();
    if words.len() % 2 != 0 {
        return Err(HleFallbackReason::EmptyDisplayList);
    }
    let Ok(rdram_bytes_u32) = u32::try_from(rdram_len) else {
        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: 0 });
    };
    let Ok(layout) = PhysicalMemoryLayout::try_new(rdram_bytes_u32) else {
        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: 0 });
    };

    let mut working_state = durable_rdp_state.fork_for_decode();
    let mut working_tmem_state = working_state.tmem().clone();
    let mut working_physical_tmem = durable_tmem.snapshot_for_hle();

    let mut current_key: Option<ColorTargetKey> = match working_state.color_image() {
        Some(ci) => key_from_color_image(
            ci,
            working_state.target_rows().rows(ci, configured_extent.height),
            rdram_len,
        )
        .ok()
        .flatten(),
        None => None,
    };
    let mut current_scissor: Option<RdpScissorRect> = working_state.scissor();
    let mut current_other_mode = working_state.other_mode();
    let mut current_fill_color: Option<FillColor> = working_state.fill_color();

    let mut touched_write_ranges: Vec<PhysicalRange> = Vec::new();
    let mut draw_count = 0usize;
    let mut prov_joiner = lowered.provenance().map(ProvenanceBatchJoiner::new);
    let mut ws_joiner = lowered
        .widescreen()
        .map(|ws| WidescreenBatchJoiner::new(ws, configured_extent.height, false));

    let rdram_view = RdramView::from_storage(rdram);

    let mut idx = 0usize;
    while idx < words.len() {
        let cmd_start = idx;
        if let Some(ws) = ws_joiner.as_mut() {
            ws.flush_zero_word_triangles_at(
                cmd_start,
                current_key,
                &working_state,
                &working_physical_tmem,
                current_scissor,
            );
        }
        let w0 = words[idx];
        let w1 = words[idx + 1];
        idx += 2;
        let opcode = ((w0 >> 24) & 0x3f) as u8;

        match opcode {
            // NoOp (0x00)
            0x00 => {}
            // RawTriangle (0x08..=0x0f)
            0x08..=0x0f => {
                let flags = TriangleFlags::from_opcode(opcode);
                let total_u32_words = (triangle_word_count(flags) as usize) * 2;
                let cmd_end = cmd_start.saturating_add(total_u32_words);
                if cmd_end > words.len() {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                idx = cmd_end;

                let Some(key) = current_key else {
                    continue;
                };
                let wants_depth = current_other_mode.depth_compare_enabled()
                    || current_other_mode.depth_update_enabled();
                let cmd_z_key = if wants_depth {
                    working_state
                        .z_image()
                        .and_then(|z| ZBufferKey::try_new(z.address(), key.extent()).ok())
                        .filter(|zk| {
                            (zk.address().get() as usize)
                                .checked_add(zk.byte_len() as usize)
                                .is_some_and(|e| e <= rdram_len)
                        })
                } else {
                    None
                };
                let scissor =
                    current_scissor.unwrap_or_else(|| full_target_scissor(key.extent()));
                draw_count += 1;
                if prov_joiner.is_none() {
                    if let Some(ws) = ws_joiner.as_mut() {
                        if ws.try_consume_gbi_triangle(
                            cmd_start,
                            cmd_end,
                            key,
                            cmd_z_key,
                            &working_state,
                            &working_physical_tmem,
                            scissor,
                        ) {
                            continue;
                        }
                        let Ok(triangle) =
                            RawTriangle::decode_u32_words(opcode, &words[cmd_start..cmd_end])
                        else {
                            return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                        };
                        ws.on_fallback_raw_triangle(
                            &triangle,
                            key,
                            &working_state,
                            &working_physical_tmem,
                            scissor,
                            false,
                        );
                    }
                    continue;
                }
                let Ok(triangle) = RawTriangle::decode_u32_words(opcode, &words[cmd_start..cmd_end])
                else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                if !touched_write_ranges.contains(&key.range()) {
                    touched_write_ranges.push(key.range());
                }
                if let Some(zk) = cmd_z_key {
                    if let Some(zr) = z_key_physical_range(zk) {
                        if !touched_write_ranges.contains(&zr) {
                            touched_write_ranges.push(zr);
                        }
                    }
                }
                if let Some(joiner) = prov_joiner.as_mut() {
                    joiner.on_raw_triangle(
                        cmd_start,
                        cmd_end,
                        key,
                        cmd_z_key,
                        &triangle,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
                if let Some(ws) = ws_joiner.as_mut() {
                    ws.on_raw_triangle(
                        cmd_start,
                        cmd_end,
                        key,
                        cmd_z_key,
                        &triangle,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
            }
            // TextureRectangle (0x24) & TextureRectangleFlip (0x25)
            0x24 | 0x25 => {
                if idx + 2 > words.len() {
                    return Err(HleFallbackReason::MalformedTexRectContinuation);
                }
                let w2 = words[idx];
                let w3 = words[idx + 1];
                idx += 2;

                let Some(key) = current_key else {
                    continue;
                };
                let mut raw_bytes = [0u8; 16];
                raw_bytes[0..4].copy_from_slice(&w0.to_be_bytes());
                raw_bytes[4..8].copy_from_slice(&w1.to_be_bytes());
                raw_bytes[8..12].copy_from_slice(&w2.to_be_bytes());
                raw_bytes[12..16].copy_from_slice(&w3.to_be_bytes());
                let Ok(raw_rect) = RawTextureRectangle::decode(opcode, &raw_bytes) else {
                    continue;
                };
                let scissor =
                    current_scissor.unwrap_or_else(|| full_target_scissor(key.extent()));
                if prov_joiner.is_some() && !touched_write_ranges.contains(&key.range()) {
                    touched_write_ranges.push(key.range());
                }
                draw_count += 1;
                if let Some(joiner) = prov_joiner.as_mut() {
                    joiner.on_texrect(
                        key,
                        &raw_rect,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
                if let Some(ws) = ws_joiner.as_mut() {
                    ws.on_texrect(
                        key,
                        &raw_rect,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
            }
            // TMEM state & loads: LoadSync (0x26), LoadTlut (0x30), SetTileSize (0x32),
            // LoadBlock (0x33), LoadTile (0x34), SetTile (0x35), SetTextureImage (0x3d)
            0x26 => {}
            0x30 | 0x32 | 0x33 | 0x34 | 0x35 | 0x3d => {
                let Ok(maybe_load) = decode_tmem_command_for_hle(
                    opcode,
                    w0,
                    w1,
                    layout,
                    &mut working_tmem_state,
                ) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                if matches!(opcode, 0x30 | 0x32 | 0x34 | 0x35) || prov_joiner.is_some() {
                    let mut delta = RdpStateDelta::default();
                    delta.set_tmem(working_tmem_state.clone());
                    working_state.apply(&delta);
                    if let Some(ws) = ws_joiner.as_mut() {
                        ws.invalidate_tiles_cache();
                    }
                }

                if let Some(load) = maybe_load {
                    if let Some(joiner) = prov_joiner.as_mut() {
                        if load.source_ranges.iter().any(|src| {
                            touched_write_ranges
                                .iter()
                                .any(|written| ranges_overlap(*src, *written))
                        }) {
                            joiner.note_tmem_feedback();
                        }
                    }
                    working_physical_tmem
                        .apply_load(&load, |addr, dst| {
                            let start = addr as usize;
                            let Some(end) = start.checked_add(dst.len()) else {
                                return false;
                            };
                            if end > rdram_len {
                                return false;
                            }
                            rdram_view.copy_logical_bytes(RdramAddr::from_offset(addr), dst);
                            true
                        })
                        .map_err(|_| HleFallbackReason::UnsupportedRdpOpcode { opcode })?;
                    if let Some(joiner) = prov_joiner.as_mut() {
                        joiner.invalidate_tmem_cache();
                    }
                    if let Some(ws) = ws_joiner.as_mut() {
                        ws.invalidate_tmem_cache();
                    }
                }
            }
            // SyncPipe (0x27), SyncTile (0x28), SyncFull (0x29)
            0x27..=0x29 => {}
            0x2a => {
                let mut delta = RdpStateDelta::default();
                delta.set_key_gb(SetKeyGbState::from_wire(w0, w1));
                working_state.apply(&delta);
            }
            0x2b => {
                let mut delta = RdpStateDelta::default();
                delta.set_key_r(SetKeyRState::from_wire(w1));
                working_state.apply(&delta);
            }
            0x2c => {
                let mut delta = RdpStateDelta::default();
                delta.set_convert(SetConvertState::from_wire(w0, w1));
                working_state.apply(&delta);
            }
            0x2d => {
                let scissor = decode_scissor(w0, w1);
                current_scissor = Some(scissor);
                let mut delta = RdpStateDelta::default();
                delta.set_scissor(scissor);
                working_state.apply(&delta);
            }
            0x2e => {
                let mut delta = RdpStateDelta::default();
                delta.set_prim_depth(PrimDepth::from_wire(w1));
                working_state.apply(&delta);
            }
            0x2f => {
                let mode = OtherMode::from_wire(w0 & 0x00ff_ffff, w1);
                current_other_mode = mode;
                let mut delta = RdpStateDelta::default();
                delta.set_other_mode(mode);
                working_state.apply(&delta);
            }
            // FillRectangle (0x36)
            0x36 => {
                let Some(key) = current_key else {
                    continue;
                };
                let lrx_q = ((w0 >> 12) & 0xfff) as u16;
                let lry_q = (w0 & 0xfff) as u16;
                let ulx_q = ((w1 >> 12) & 0xfff) as u16;
                let uly_q = (w1 & 0xfff) as u16;
                let scissor =
                    current_scissor.unwrap_or_else(|| full_target_scissor(key.extent()));
                let fill = FillRectangle::from_wire_fields(ulx_q, uly_q, lrx_q, lry_q);
                if prov_joiner.is_some() && !touched_write_ranges.contains(&key.range()) {
                    touched_write_ranges.push(key.range());
                }
                draw_count += 1;
                if let (Some(joiner), Some(fill_color)) =
                    (prov_joiner.as_mut(), current_fill_color)
                {
                    joiner.on_fill_rect(key, current_other_mode, fill_color, fill, scissor, false);
                }
                if let Some(ws) = ws_joiner.as_mut() {
                    ws.on_fill_rect(
                        key,
                        current_other_mode,
                        current_fill_color,
                        fill,
                        &working_state,
                        &working_physical_tmem,
                        scissor,
                        false,
                    );
                }
            }
            0x37 => {
                let fill_color = FillColor::from_wire(w1);
                current_fill_color = Some(fill_color);
                let mut delta = RdpStateDelta::default();
                delta.set_fill_color(fill_color);
                working_state.apply(&delta);
            }
            0x38 => {
                let mut delta = RdpStateDelta::default();
                delta.set_fog_color(Color4::from_wire(w1));
                working_state.apply(&delta);
            }
            0x39 => {
                let mut delta = RdpStateDelta::default();
                delta.set_blend_color(Color4::from_wire(w1));
                working_state.apply(&delta);
            }
            0x3a => {
                let mut delta = RdpStateDelta::default();
                delta.set_prim_color(PrimColor::from_wire(w0, w1));
                working_state.apply(&delta);
            }
            0x3b => {
                let mut delta = RdpStateDelta::default();
                delta.set_env_color(Color4::from_wire(w1));
                working_state.apply(&delta);
            }
            0x3c => {
                let mut delta = RdpStateDelta::default();
                delta.set_combine(CombineParams::from_wire(w0, w1));
                working_state.apply(&delta);
            }
            0x3e => {
                let Ok(addr) = layout.address(w1 & 0x00ff_ffff) else {
                    return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                };
                let mut delta = RdpStateDelta::default();
                delta.set_z_image(ZImage::from_wire(addr));
                working_state.apply(&delta);
            }
            0x3f => {
                let width = u32::from(fn64_render::raw_rdp_image_width(w0));
                let raw_addr = w1 & 0x00ff_ffff;
                if let Some((fmt, size, _target_fmt)) = decode_rdp_image_format_and_size(w0) {
                    if raw_addr.is_multiple_of(8) {
                        if let Ok(addr) = layout.address(raw_addr) {
                            let image = ColorImage::from_wire(fmt, size, width, addr);
                            let rows = working_state
                                .target_rows()
                                .rows(image, configured_extent.height);
                            current_key = key_from_color_image(image, rows, rdram_len)
                                .ok()
                                .flatten();
                            let mut delta = RdpStateDelta::default();
                            delta.set_color_image(image);
                            working_state.apply(&delta);
                        } else {
                            current_key = None;
                        }
                    } else {
                        current_key = None;
                    }
                } else {
                    current_key = None;
                }
            }
            _ => {
                return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
            }
        }
    }

    if let Some(ws) = ws_joiner.as_mut() {
        ws.flush_zero_word_triangles_at(
            words.len(),
            current_key,
            &working_state,
            &working_physical_tmem,
            current_scissor,
        );
    }

    let pending_provenance = prov_joiner
        .and_then(|joiner| joiner.finish(lowered.active_3d_matrix_count(), draw_count.max(1)));
    let mut pending_widescreen = ws_joiner.and_then(WidescreenBatchJoiner::finish);
    // Shadow-HLE observation runs alongside canonical LLE raw-DPC execution,
    // which has already updated `CommittedGeometry::histories` for this task.
    // Leaving `touched_ranges` populated here would cause
    // `publish_hle_widescreen_pass` to evict the just-published 4:3 HD banks
    // and depth lineages, forcing a 1x SD fallback whenever a subsequent task
    // falls back to 4:3. Direct-HLE (`build_hle_rdp_batches`) keeps
    // `touched_ranges` populated because LLE did not run.
    if let Some(ws) = pending_widescreen.as_mut() {
        ws.touched_ranges.clear();
    }
    Ok((pending_provenance, pending_widescreen))
}
