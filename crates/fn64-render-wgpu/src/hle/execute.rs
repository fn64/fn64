//! Atomic HLE RDP execution bridge from [`LoweredDisplayList`] onto an isolated
//! [`crate::targets::rdp_raster::session::GpuRdpRasterSession`] (or
//! [`CpuRdpRasterBackend`] on adapterless hosts) with bounded task-local staging.
//!
//! Two-phase atomicity:
//! 1. **Validate & batch (pure, read-only):** fork the backend's durable
//!    [`RdpState`], decode all lowered RDP words into strongly-typed
//!    [`RdpDrawBatch`] runs, and apply register mutations only to the fork. Any
//!    unsupported RDP command returns `Err(HleFallbackReason::..)` before
//!    touching guest RDRAM, durable RDP state, or live GPU residency.
//! 2. **Speculatively execute into bounded shadow:** execute every run on an
//!    isolated raster session (never the live raw-DPC session) and store the
//!    resulting logical bytes in a bounded per-target shadow (`<= 16 MiB`).
//!    Only after EVERY run succeeds does the caller commit RDRAM writes,
//!    durable [`RdpState`], and overlapping live residency invalidations.

use fn64_render_ir::PhysicalMemoryLayout;
use fn64_runtime::{RdramAddr, RdramView};

use crate::state::{ColorImage, FillColor, OtherMode, RdpState, RdpStateDelta, ZImage};
use crate::targets::HiddenCoveragePublication;
use crate::targets::RdramHiddenCoverage;
use crate::targets::rdp_raster::cpu::CpuRdpRasterBackend;
use crate::targets::rdp_raster::session::{DepthAttachmentSeed, GpuRdpRasterSession};
use crate::targets::rdp_raster::{
    RdpBatchDepthAttachment, RdpDrawBatch, RdpDrawCommand, RdpFillRectOp, RdpRasterBackend,
    SurfaceSeed,
};
use crate::targets::{
    ColorCoverageState, ColorTargetExtent, ColorTargetFormat, ColorTargetKey, RdpScissorRect,
    TriangleTargetExtent,
};
use crate::{Coverage, FillRectangle, ImageFormat, PixelSize};

use super::{HleFallbackReason, LoweredDisplayList};

/// Hard upper bound on task-local HLE staged framebuffer bytes (16 MiB, 2×
/// maximum N64 Expansion Pak RDRAM), preventing unbounded allocation under
/// adversarial multi-target display lists.
pub(crate) const MAX_HLE_STAGED_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct StagedHleTargetWrite {
    pub(crate) key: ColorTargetKey,
    pub(crate) bytes: Vec<u8>,
    pub(crate) hidden_publication: HiddenCoveragePublication,
}

pub(crate) struct CommittedHleExecution {
    pub(crate) rdp_state: RdpState,
    pub(crate) staged_writes: Vec<StagedHleTargetWrite>,
}

struct TargetBatchRun {
    key: ColorTargetKey,
    batch: RdpDrawBatch,
    first_fill_covers_full_target: bool,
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

fn key_from_color_image(
    ci: ColorImage,
    configured_extent: TriangleTargetExtent,
    rdram_len: usize,
) -> Option<ColorTargetKey> {
    let fmt = ColorTargetFormat::try_from_rdp(ci.format(), ci.size()).ok()?;
    let extent = ColorTargetExtent::try_new(ci.width(), configured_extent.height).ok()?;
    let key = ColorTargetKey::try_new(ci.address(), extent, fmt).ok()?;
    let range = key.range();
    let end = (range.start().get() as usize).checked_add(range.len() as usize)?;
    (end <= rdram_len).then_some(key)
}

/// Phase 1 (pure, read-only): validate and lower all raw RDP words into
/// strongly-typed per-target [`RdpDrawBatch`] runs while updating a forked
/// [`RdpState`].
fn build_hle_rdp_batches(
    lowered: &LoweredDisplayList,
    durable_rdp_state: &RdpState,
    configured_extent: TriangleTargetExtent,
    rdram_len: usize,
) -> Result<(Vec<TargetBatchRun>, RdpState), HleFallbackReason> {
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
    let mut current_key: Option<ColorTargetKey> = working_state
        .color_image()
        .and_then(|ci| key_from_color_image(ci, configured_extent, rdram_len));
    let mut current_scissor: Option<RdpScissorRect> = working_state.scissor();
    let mut current_other_mode = working_state
        .other_mode()
        .unwrap_or_else(|| OtherMode::from_wire(0, 0));
    let mut current_fill_color: Option<FillColor> = working_state.fill_color();

    let mut runs: Vec<(ColorTargetKey, Vec<RdpDrawCommand>, bool)> = Vec::new();

    let mut idx = 0usize;
    while idx < words.len() {
        let w0 = words[idx];
        let w1 = words[idx + 1];
        idx += 2;
        let opcode = ((w0 >> 24) & 0x3f) as u8;

        match opcode {
            // SyncLoad (0x26), SyncPipe (0x27), SyncTile (0x28), SyncFull (0x29)
            0x26..=0x29 => {}
            // SetScissor (0x2d)
            0x2d => {
                let scissor = decode_scissor(w0, w1);
                current_scissor = Some(scissor);
                let mut delta = RdpStateDelta::default();
                delta.set_scissor(scissor);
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
            // SetFillColor (0x37)
            0x37 => {
                let fill_color = FillColor::from_wire(w1);
                current_fill_color = Some(fill_color);
                let mut delta = RdpStateDelta::default();
                delta.set_fill_color(fill_color);
                working_state.apply(&delta);
            }
            // SetZImage (0x3e) — persisted into working_state with the installed
            // RDRAM layout so subsequent raw-DPC packets observe it cleanly.
            0x3e => {
                let Ok(addr) = layout.address(w1 & 0x00ff_ffff) else {
                    return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                };
                let mut delta = RdpStateDelta::default();
                delta.set_z_image(ZImage::from_wire(addr));
                working_state.apply(&delta);
            }
            // SetColorImage (0x3f) — matches raw_dpc/mod.rs: 12-bit width + 64B alignment + installed layout.
            0x3f => {
                let width = (w0 & 0x0fff) + 1;
                let Some((fmt, size, target_fmt)) = decode_rdp_image_format_and_size(w0) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                let raw_addr = w1 & 0x00ff_ffff;
                if !raw_addr.is_multiple_of(64) {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                }
                let Ok(addr) = layout.address(raw_addr) else {
                    return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                };
                let Ok(extent) = ColorTargetExtent::try_new(width, configured_extent.height) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
                let Ok(key) = ColorTargetKey::try_new(addr, extent, target_fmt) else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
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
                delta.set_color_image(ColorImage::from_wire(fmt, size, width, addr));
                working_state.apply(&delta);
            }
            // FillRectangle (0x36)
            0x36 => {
                let Some(key) = current_key else {
                    return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
                };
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
                    continue;
                };

                let covers_full = false;
                let cmd = RdpDrawCommand::FillRect(op);
                if let Some((last_key, last_cmds, _)) = runs.last_mut() {
                    if *last_key == key {
                        last_cmds.push(cmd);
                        continue;
                    }
                }
                runs.push((key, vec![cmd], covers_full));
            }
            // Any other RDP command (e.g. SetCombine, LoadTile, TexRect, Triangle)
            // declines atomically before any RDRAM or GPU state is mutated.
            _ => {
                return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode });
            }
        }
    }

    let mut batches = Vec::with_capacity(runs.len());
    for (key, cmds, first_fill_covers_full_target) in runs {
        let batch = RdpDrawBatch::try_new(key, cmds)
            .map_err(|_| HleFallbackReason::UnsupportedRdpOpcode { opcode: 0x36 })?;
        batches.push(TargetBatchRun {
            key,
            batch,
            first_fill_covers_full_target,
        });
    }
    Ok((batches, working_state))
}

fn seed_coverage_from_visible_bits(key: ColorTargetKey, bytes: &[u8]) -> ColorCoverageState {
    let mut cov = ColorCoverageState::unknown(key.extent());
    match key.format() {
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

/// Reads logical RDRAM bytes for `key`, overlaying any earlier staged HLE
/// target writes from the same task so intra-task multi-target coherence holds
/// without mutating guest `rdram` before the entire task succeeds.
fn read_seed_with_staged_overlay(
    rdram: &[u8],
    staged_targets: &[StagedHleTargetWrite],
    key: ColorTargetKey,
    out: &mut Vec<u8>,
) {
    let range = key.range();
    let dst_start = range.start().get() as usize;
    let dst_len = range.len() as usize;
    let dst_end = dst_start + dst_len;

    out.resize(dst_len, 0);
    RdramView::from_storage(rdram).copy_logical_bytes(RdramAddr::from_offset(range.start().get()), out);

    for prior in staged_targets {
        let prior_range = prior.key.range();
        let src_start = prior_range.start().get() as usize;
        let src_end = src_start + prior_range.len() as usize;
        let ov_start = dst_start.max(src_start);
        let ov_end = dst_end.min(src_end);
        if ov_start < ov_end {
            let len = ov_end - ov_start;
            out[ov_start - dst_start..ov_start - dst_start + len]
                .copy_from_slice(&prior.bytes[ov_start - src_start..ov_start - src_start + len]);
        }
    }
}

/// Executes a [`LoweredDisplayList`] atomically into a bounded task-local
/// shadow using an isolated `hle_gpu_session` (never the live raw-DPC session).
///
/// On `Err(_)`, guest `rdram`, durable `RdpState`, `ColorTargetRegistry`, and
/// live `rdp_raster_session` are guaranteed 100% untouched.
pub(crate) fn execute_lowered_display_list_inner(
    lowered: &LoweredDisplayList,
    rdram: &[u8],
    durable_rdp_state: &RdpState,
    hidden_coverage: Option<&RdramHiddenCoverage>,
    configured_extent: TriangleTargetExtent,
    mut hle_gpu_session: Option<&mut GpuRdpRasterSession>,
    fail_on_run_index: Option<usize>,
    max_staged_bytes: usize,
) -> Result<CommittedHleExecution, HleFallbackReason> {
    let (runs, working_rdp_state) =
        build_hle_rdp_batches(lowered, durable_rdp_state, configured_extent, rdram.len())?;

    let mut staged_writes: Vec<StagedHleTargetWrite> = Vec::new();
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
            return Err(HleFallbackReason::UnsupportedRdpOpcode { opcode: 0x36 });
        }

        let key = run.key;
        let byte_len = key.range().len() as usize;

        // Check bounded staging memory before allocating/executing.
        let existing_pos = staged_writes.iter().position(|w| w.key == key);
        if existing_pos.is_none() {
            let next_total = staged_bytes_total.saturating_add(byte_len);
            if next_total > max_staged_bytes {
                return Err(HleFallbackReason::StagingBudgetExceeded);
            }
        }

        let mut seed_bytes = Vec::new();
        let seed_cov;
        let seed = if run.first_fill_covers_full_target {
            SurfaceSeed::ZeroedFullCoverage
        } else {
            read_seed_with_staged_overlay(rdram, &staged_writes, key, &mut seed_bytes);
            seed_cov = match task_hidden_coverage.as_ref().or(hidden_coverage) {
                Some(hidden) => hidden.project(key, &seed_bytes),
                None => seed_coverage_from_visible_bits(key, &seed_bytes),
            };
            SurfaceSeed::Existing {
                bytes: &seed_bytes,
                coverage: &seed_cov,
            }
        };

        let (result_bytes, result_coverage) = if let Some(session) = hle_gpu_session.as_deref_mut()
        {
            session.invalidate(key);
            session.invalidate_z_overlapping_range_except(key.range(), None);
            let res = session
                .submit_batch(seed, DepthAttachmentSeed::None, &run.batch)
                .map_err(|_| HleFallbackReason::UnsupportedRdpOpcode { opcode: 0x36 })
                .and_then(|_fences| {
                    let rb = session
                        .materialize_lazy(key)
                        .ok()
                        .flatten()
                        .ok_or(HleFallbackReason::UnsupportedRdpOpcode { opcode: 0x36 })?;
                    Ok((rb.bytes, rb.coverage))
                });
            // Always evict from the isolated HLE session so each run starts clean.
            session.invalidate(key);
            res?
        } else {
            let mut cpu = CpuRdpRasterBackend::new();
            cpu.create_surface(key, seed)
                .and_then(|mut surf| {
                    let fences =
                        cpu.submit_batch(&mut surf, RdpBatchDepthAttachment::None, &run.batch)?;
                    cpu.readback_surface(&surf, fences.color_fence())
                        .map(|rb| (rb.bytes, rb.coverage))
                })
                .map_err(|_| HleFallbackReason::UnsupportedRdpOpcode { opcode: 0x36 })?
        };

        let hidden_publication =
            HiddenCoveragePublication::try_new(key, &result_bytes, &result_coverage)
                .map_err(|_| HleFallbackReason::UnsupportedRdpOpcode { opcode: 0x36 })?;
        if let Some(local_hidden) = task_hidden_coverage.as_mut() {
            hidden_publication.apply_ref(local_hidden);
        }

        let entry = StagedHleTargetWrite {
            key,
            bytes: result_bytes,
            hidden_publication,
        };

        // Keep execution-order semantics for distinct overlapping keys while
        // updating identical keys in place so alternating A<->B<->A targets stay
        // bounded to O(unique touched keys).
        if let Some(pos) = existing_pos {
            let _ = staged_writes.remove(pos);
            staged_writes.push(entry);
        } else {
            staged_bytes_total = staged_bytes_total.saturating_add(byte_len);
            staged_writes.push(entry);
        }
    }

    Ok(CommittedHleExecution {
        rdp_state: working_rdp_state,
        staged_writes,
    })
}
