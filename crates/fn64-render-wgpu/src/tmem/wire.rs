//! Public RDP texture-command wire fields.
//!
//! Opcode and field masks are transcribed from the public SGI *Nintendo 64
//! RDP Command Summary*, Tables 1, 3, and 6–10. The zero-origin case of
//! LoadTLUT follows public libultra `gbi.h`'s `gDPLoadTLUTCmd` macro.
//! Fn64's M4.0/M4.1 design documents define ownership and transactional
//! staging. RT64 supplies behavioral evidence only.

use fn64_render_ir::{
    AccessMode, AccessPurpose, OperationId, PhysicalMemoryLayout, PhysicalRange,
    ResourceAccess, ResourceJournal, ResourceJournalLimits, ResourceRegion, TmemRange,
    MAX_RESOURCE_ACCESSES,
};

use crate::{ImageFormat, PixelSize};

use super::types::{
    landed_block_words, project_tmem_transfer_word, tlut_source_stride, LoadBlockTexelCount,
    TmemLoadNoOp, TmemLoadNoOpRule,
};
use super::{
    TextureImage, TileAddressMode, TileCoordinate, TileDescriptor, TileIndex, TileSize,
    TlutEntryCount, TmemDxt, TmemLoad, TmemLoadDestinationPlan, TmemLoadKind,
    TmemLoadSourceIdentity, TmemLoadSourcePlan, TmemState, TmemTransferLayout,
    TmemTransferPhysicalWord, TmemTransferPlan, TmemTransferWordCount, TmemWordAddress,
};

pub(crate) const LOAD_SYNC: u8 = 0x26;
pub(crate) const LOAD_TLUT: u8 = 0x30;
pub(crate) const SET_TILE_SIZE: u8 = 0x32;
pub(crate) const LOAD_BLOCK: u8 = 0x33;
pub(crate) const LOAD_TILE: u8 = 0x34;
pub(crate) const SET_TILE: u8 = 0x35;
pub(crate) const SET_TEXTURE_IMAGE: u8 = 0x3d;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TmemSourcePlanStart {
    identity: TmemLoadSourceIdentity,
    access_index: u32,
    operation: OperationId,
}

impl TmemSourcePlanStart {
    pub(crate) const fn new(
        identity: TmemLoadSourceIdentity,
        access_index: u32,
        operation: OperationId,
    ) -> Self {
        Self {
            identity,
            access_index,
            operation,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TmemCommand {
    SetTextureImage(TextureImage),
    SetTile {
        tile: TileIndex,
        descriptor: TileDescriptor,
    },
    SetTileSize {
        tile: TileIndex,
        size: TileSize,
    },
    LoadSync(super::TmemLoadEpoch),
    LoadBlock(TmemLoad),
    LoadTile(TmemLoad),
    LoadTlut(TmemLoad),
    /// A LoadTile or LoadBlock whose span rule moves no texels; TMEM state
    /// is left untouched.
    LoadNoOp(TmemLoadNoOp),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TmemWireError {
    reason: &'static str,
}

impl TmemWireError {
    const fn new(reason: &'static str) -> Self {
        Self { reason }
    }

    pub(crate) const fn reason(self) -> &'static str {
        self.reason
    }
}

/// Journal-free TMEM load plan produced by [`decode_tmem_command_for_hle`] for
/// speculative Graphics HLE execution, reusing the exact same wire validation,
/// `transfer_shape`, and `project_tmem_transfer_word` math as raw-DPC without
/// forging `fn64-render-ir` submission identities.
#[derive(Clone, Debug)]
pub(crate) struct HleTmemLoad {
    pub(crate) epoch: super::TmemLoadEpoch,
    pub(crate) descriptor: TileDescriptor,
    pub(crate) image_size: PixelSize,
    pub(crate) kind: TmemLoadKind,
    pub(crate) layout: TmemTransferLayout,
    pub(crate) transfer_words: TmemTransferWordCount,
    pub(crate) words_per_row: u16,
    pub(crate) source_ranges: Vec<PhysicalRange>,
}

pub(crate) fn decode_tmem_command_for_hle(
    opcode: u8,
    w0: u32,
    w1: u32,
    layout: PhysicalMemoryLayout,
    state: &mut TmemState,
) -> Result<Option<HleTmemLoad>, TmemWireError> {
    match opcode {
        SET_TEXTURE_IMAGE => {
            let image = decode_texture_image(w0, w1, layout)?;
            state.set_texture_image(image);
            Ok(None)
        }
        SET_TILE => {
            let tile = tile_index(w1)?;
            let descriptor = decode_tile_descriptor(w0, w1)?;
            state.set_tile(tile, descriptor);
            Ok(None)
        }
        SET_TILE_SIZE => {
            let tile = tile_index(w1)?;
            let size = tile_size(w0, w1)?;
            state.set_tile_size(tile, size);
            Ok(None)
        }
        LOAD_SYNC => {
            let _ = state.load_sync().map_err(TmemWireError::new)?;
            Ok(None)
        }
        LOAD_BLOCK => {
            let tile = tile_index(w1)?;
            let source_s = coordinate((w0 >> 12) & 0x0fff)?;
            let source_t = coordinate(w0 & 0x0fff)?;
            let high_s = coordinate((w1 >> 12) & 0x0fff)?;
            let Ok(texels) = LoadBlockTexelCount::from_wire(source_s, high_s) else {
                return Ok(None);
            };
            let (epoch, image, descriptor) = state
                .load_inputs(tile, layout)
                .map_err(TmemWireError::new)?;
            if image.format() == ImageFormat::Yuv {
                return Err(TmemWireError::new("YUV LoadBlock is deferred"));
            }
            let dxt = TmemDxt::try_new((w1 & 0x0fff) as u16).map_err(TmemWireError::new)?;
            let texels = u32::from(texels.get().get());
            let start_texel = u32::from(source_t.raw())
                .checked_mul(u32::from(image.width()))
                .and_then(|v| v.checked_add(u32::from(source_s.raw())))
                .ok_or(TmemWireError::new("LoadBlock source texel offset overflows"))?;
            let block_bytes = texel_bytes(image.size(), texels)?
                .div_ceil(8)
                .checked_mul(8)
                .ok_or(TmemWireError::new("LoadBlock padded byte count overflows"))?;
            let range = source_row_range(layout, image, start_texel, block_bytes, "LoadBlock")?;
            let size = TileSize::from_wire(
                source_s,
                source_t,
                high_s,
                coordinate(u32::from(dxt.get()))?,
            );
            let kind = TmemLoadKind::Block {
                source_s,
                source_t,
                high_s,
                dxt,
            };
            let shape = transfer_shape(block_bytes, image, descriptor, kind)?;
            state.commit_hle_load(tile, epoch, size);
            Ok(Some(HleTmemLoad {
                epoch,
                descriptor,
                image_size: image.size(),
                kind,
                layout: shape.layout,
                transfer_words: shape.transfer_words,
                words_per_row: shape.words_per_row,
                source_ranges: vec![range],
            }))
        }
        LOAD_TILE => {
            let tile = tile_index(w1)?;
            let bounds = tile_size(w0, w1)?;
            let Ok(extent) = bounds.load_tile_extent() else {
                return Ok(None);
            };
            let (epoch, image, descriptor) = state
                .load_inputs(tile, layout)
                .map_err(TmemWireError::new)?;
            if image.format() == ImageFormat::Yuv {
                return Err(TmemWireError::new("YUV LoadTile is deferred"));
            }
            let low_s = u32::from(bounds.low_s().integer());
            let low_t = u32::from(bounds.low_t().integer());
            let high_t = low_t + u32::from(extent.rows().get()) - 1;
            let width = u32::from(extent.width().get());
            let row_bytes = texel_bytes(image.size(), width)?;
            let padded_row_bytes = row_bytes
                .div_ceil(8)
                .checked_mul(8)
                .ok_or(TmemWireError::new("LoadTile padded row byte count overflows"))?;
            let rows = usize::try_from(high_t - low_t + 1)
                .map_err(|_| TmemWireError::new("LoadTile row count overflows usize"))?;
            if rows > MAX_RESOURCE_ACCESSES {
                return Err(TmemWireError::new("LoadTile exceeds access limit"));
            }
            let mut ranges = Vec::with_capacity(rows);
            for row in low_t..=high_t {
                let first = row
                    .checked_mul(u32::from(image.width()))
                    .and_then(|v| v.checked_add(low_s))
                    .ok_or(TmemWireError::new("LoadTile source texel offset overflows"))?;
                ranges.push(source_row_range(
                    layout,
                    image,
                    first,
                    padded_row_bytes,
                    "LoadTile",
                )?);
            }
            let kind = TmemLoadKind::Tile { bounds };
            let total_bytes = padded_row_bytes
                .checked_mul(u32::try_from(rows).unwrap_or(u32::MAX))
                .ok_or(TmemWireError::new("LoadTile total bytes overflow"))?;
            let shape = transfer_shape(total_bytes, image, descriptor, kind)?;
            state.commit_hle_load(tile, epoch, bounds);
            Ok(Some(HleTmemLoad {
                epoch,
                descriptor,
                image_size: image.size(),
                kind,
                layout: shape.layout,
                transfer_words: shape.transfer_words,
                words_per_row: shape.words_per_row,
                source_ranges: ranges,
            }))
        }
        LOAD_TLUT => {
            let tile = tile_index(w1)?;
            let bounds = tile_size(w0, w1)?;
            if bounds.high_t().integer() < bounds.low_t().integer() {
                return Ok(None);
            }
            let (epoch, image, descriptor) = state
                .load_inputs(tile, layout)
                .map_err(TmemWireError::new)?;
            if image.format() == ImageFormat::Yuv {
                return Err(TmemWireError::new("YUV LoadTlut is deferred"));
            }
            let TlutSource { entries: count, start, end } = tlut_source(image, bounds)?;
            let byte_len = end - start;
            let range = layout
                .range(start, end)
                .map_err(|_| TmemWireError::new("LoadTlut source exceeds RDRAM"))?;
            let kind = TmemLoadKind::Tlut {
                bounds,
                entries: count,
            };
            let shape = transfer_shape(byte_len, image, descriptor, kind)?;
            state.commit_hle_load(tile, epoch, bounds);
            Ok(Some(HleTmemLoad {
                epoch,
                descriptor,
                image_size: image.size(),
                kind,
                layout: shape.layout,
                transfer_words: shape.transfer_words,
                words_per_row: shape.words_per_row,
                source_ranges: vec![range],
            }))
        }
        _ => Err(TmemWireError::new("opcode is not a TMEM command")),
    }
}

pub(crate) fn decode_tmem_command(
    opcode: u8,
    w0: u32,
    w1: u32,
    layout: PhysicalMemoryLayout,
    state: &mut TmemState,
    source_start: TmemSourcePlanStart,
) -> Result<(TmemCommand, Vec<ResourceAccess>), TmemWireError> {
    match opcode {
        SET_TEXTURE_IMAGE => {
            let image = decode_texture_image(w0, w1, layout)?;
            state.set_texture_image(image);
            Ok((TmemCommand::SetTextureImage(image), Vec::new()))
        }
        SET_TILE => {
            let tile = tile_index(w1)?;
            let descriptor = decode_tile_descriptor(w0, w1)?;
            state.set_tile(tile, descriptor);
            Ok((TmemCommand::SetTile { tile, descriptor }, Vec::new()))
        }
        SET_TILE_SIZE => {
            let tile = tile_index(w1)?;
            let size = tile_size(w0, w1)?;
            state.set_tile_size(tile, size);
            Ok((TmemCommand::SetTileSize { tile, size }, Vec::new()))
        }
        LOAD_SYNC => {
            let epoch = state.load_sync().map_err(TmemWireError::new)?;
            Ok((TmemCommand::LoadSync(epoch), Vec::new()))
        }
        LOAD_BLOCK => decode_load_block(
            w0,
            w1,
            layout,
            state,
            source_start.identity,
            source_start.access_index,
            source_start.operation,
        ),
        LOAD_TILE => decode_load_tile(
            w0,
            w1,
            layout,
            state,
            source_start.identity,
            source_start.access_index,
            source_start.operation,
        ),
        LOAD_TLUT => decode_load_tlut(
            w0,
            w1,
            layout,
            state,
            source_start.identity,
            source_start.access_index,
            source_start.operation,
        ),
        _ => Err(TmemWireError::new("opcode is not a TMEM command")),
    }
}

fn decode_texture_image(
    w0: u32,
    w1: u32,
    layout: PhysicalMemoryLayout,
) -> Result<TextureImage, TmemWireError> {
    let format = ImageFormat::from_wire(w0 >> 21);
    let size = pixel_size((w0 >> 19) & 3);
    let width = u16::try_from((w0 & 0x0fff) + 1)
        .map_err(|_| TmemWireError::new("SetTextureImage width overflows u16"))?;
    // Keep SGI Table 3's 26-bit payload in the raw command. Model the
    // low 24 bits as in stock RT64 (docs/HARDWARE-AMBIGUITY.md).
    // This is a register write. LoadBlock, LoadTile and LoadTLUT validate
    // the actual read ranges against the installed layout (Tables 7–10).
    let address = fn64_render_ir::PhysicalAddress::try_new(
        w1 & (fn64_render_ir::RDP_PHYSICAL_ADDRESS_BYTES - 1),
    )
    .expect("masked texture address fits the RDP bus");
    Ok(TextureImage::from_wire(format, size, width, address, layout))
}

fn decode_tile_descriptor(w0: u32, w1: u32) -> Result<TileDescriptor, TmemWireError> {
    Ok(TileDescriptor::from_wire(
        ImageFormat::from_wire(w0 >> 21),
        pixel_size((w0 >> 19) & 3),
        ((w0 >> 9) & 0x01ff) as u16,
        TmemWordAddress::try_new((w0 & 0x01ff) as u16).map_err(TmemWireError::new)?,
        ((w1 >> 20) & 0x0f) as u8,
        TileAddressMode::from_wire(((w1 >> 18) & 3) as u8),
        ((w1 >> 14) & 0x0f) as u8,
        ((w1 >> 10) & 0x0f) as u8,
        TileAddressMode::from_wire(((w1 >> 8) & 3) as u8),
        ((w1 >> 4) & 0x0f) as u8,
        (w1 & 0x0f) as u8,
    ))
}

fn decode_load_block(
    w0: u32,
    w1: u32,
    layout: PhysicalMemoryLayout,
    state: &mut TmemState,
    source_identity: TmemLoadSourceIdentity,
    first_access_index: u32,
    first_operation: OperationId,
) -> Result<(TmemCommand, Vec<ResourceAccess>), TmemWireError> {
    let tile = tile_index(w1)?;
    let source_s = coordinate((w0 >> 12) & 0x0fff)?;
    let source_t = coordinate(w0 & 0x0fff)?;
    let high_s = coordinate((w1 >> 12) & 0x0fff)?;
    let texels = match LoadBlockTexelCount::from_wire(source_s, high_s) {
        Ok(texels) => u32::from(texels.get().get()),
        Err(rule) => return Ok(load_no_op(tile, rule)),
    };
    let (epoch, image, descriptor) = state
        .load_inputs(tile, layout)
        .map_err(TmemWireError::new)?;
    let dxt = TmemDxt::try_new((w1 & 0x0fff) as u16).map_err(TmemWireError::new)?;
    // TL is the whole 12-bit field, an integer texel row: paraLLEl-RDP
    // `rdp_device.cpp` 644 extracts `tlo` as 12 bits and `load_tile`
    // (`rdp_renderer.cpp` 3288) uses it unshifted as the Block upload row.
    let start_texel = u32::from(source_t.raw())
        .checked_mul(u32::from(image.width()))
        .and_then(|value| value.checked_add(u32::from(source_s.raw())))
        .ok_or(TmemWireError::new(
            "LoadBlock source texel offset overflows",
        ))?;
    // Padded to whole 64-bit words: hardware copies whole words, so the last
    // word of the block reads its remaining bytes from adjacent RDRAM. See
    // `source_row_region`.
    let block_bytes = texel_bytes(image.size(), texels)?
        .div_ceil(8)
        .checked_mul(8)
        .ok_or(TmemWireError::new("LoadBlock padded byte count overflows"))?;
    let mut ranges = Vec::with_capacity(1);
    push_source_row_regions(
        layout,
        image,
        start_texel,
        block_bytes,
        "LoadBlock source range",
        &mut ranges,
    )?;
    let (source_plan, mut accesses) = source_accesses(
        source_identity,
        first_access_index,
        first_operation,
        ranges,
    )?;
    let size = TileSize::from_wire(
        source_s,
        source_t,
        high_s,
        coordinate(u32::from(dxt.get()))?,
    );
    let kind = TmemLoadKind::Block {
        source_s,
        source_t,
        high_s,
        dxt,
    };
    let transfer_plan = transfer_plan(
        source_plan,
        TransferInputs {
            epoch,
            tile,
            image,
            descriptor,
            kind,
        },
        first_access_index,
        first_operation,
        &mut accesses,
    )?;
    let load = TmemLoad::new(epoch, tile, image, descriptor, kind, transfer_plan);
    state.commit_load(load, size);
    Ok((TmemCommand::LoadBlock(load), accesses))
}

fn decode_load_tile(
    w0: u32,
    w1: u32,
    layout: PhysicalMemoryLayout,
    state: &mut TmemState,
    source_identity: TmemLoadSourceIdentity,
    first_access_index: u32,
    first_operation: OperationId,
) -> Result<(TmemCommand, Vec<ResourceAccess>), TmemWireError> {
    let tile = tile_index(w1)?;
    let bounds = tile_size(w0, w1)?;
    let extent = match bounds.load_tile_extent() {
        Ok(extent) => extent,
        Err(rule) => return Ok(load_no_op(tile, rule)),
    };
    let (epoch, image, descriptor) = state
        .load_inputs(tile, layout)
        .map_err(TmemWireError::new)?;
    let low_s = u32::from(bounds.low_s().integer());
    let low_t = u32::from(bounds.low_t().integer());
    let high_t = low_t + u32::from(extent.rows().get()) - 1;
    // SGI RDP Command Summary Table 7 treats `SetTextureImage.width` as the
    // source row stride, not a horizontal clip on `LoadTile`'s `lrs` (`high_s`).
    // Matching `fn64-render-reference::gbi::tmem::load_tile_into_tmem`, rows
    // advance by `image.width()` texels. Each padded row is independently
    // classified as backed or wholly unpopulated by `source_row_region`.
    let width = u32::from(extent.width().get());
    // **One padded access PER ROW, including the full-width case.**
    //
    // The collapsed single-range form this used for full-width loads cannot
    // express row-local padding: each row's last 64-bit word reads bytes
    // beyond that row's logical texels, so the reads are per-row spans with
    // gaps, not one contiguous run. Hardware drives `wordsPerRow` whole-word
    // copies per row (`rt64_rdp.cpp:459-468`), which is exactly this shape.
    let row_bytes = texel_bytes(image.size(), width)?;
    let padded_row_bytes = row_bytes
        .div_ceil(8)
        .checked_mul(8)
        .ok_or(TmemWireError::new(
            "LoadTile padded row byte count overflows",
        ))?;
    let ranges = {
        let rows = usize::try_from(high_t - low_t + 1)
            .map_err(|_| TmemWireError::new("LoadTile row count overflows usize"))?;
        if rows > MAX_RESOURCE_ACCESSES {
            return Err(TmemWireError::new(
                "LoadTile exceeds the bounded resource-plan access count",
            ));
        }
        let mut ranges = Vec::with_capacity(rows);
        for row in low_t..=high_t {
            let first = row
                .checked_mul(u32::from(image.width()))
                .and_then(|value| value.checked_add(low_s))
                .ok_or(TmemWireError::new("LoadTile source texel offset overflows"))?;
            push_source_row_regions(
                layout,
                image,
                first,
                padded_row_bytes,
                "LoadTile source row",
                &mut ranges,
            )?;
            if ranges.len() > MAX_RESOURCE_ACCESSES {
                return Err(TmemWireError::new(
                    "LoadTile exceeds the bounded resource-plan access count",
                ));
            }
        }
        ranges
    };
    let (source_plan, mut accesses) =
        source_accesses(source_identity, first_access_index, first_operation, ranges)?;
    let kind = TmemLoadKind::Tile { bounds };
    let transfer_plan = transfer_plan(
        source_plan,
        TransferInputs {
            epoch,
            tile,
            image,
            descriptor,
            kind,
        },
        first_access_index,
        first_operation,
        &mut accesses,
    )?;
    let load = TmemLoad::new(epoch, tile, image, descriptor, kind, transfer_plan);
    state.commit_load(load, bounds);
    Ok((TmemCommand::LoadTile(load), accesses))
}

struct TlutSource {
    entries: TlutEntryCount,
    start: u32,
    end: u32,
}

// paraLLEl-RDP `rdp_renderer.cpp` `load_tile_iteration` + `shaders/tmem_update.comp`
// `update_tmem_lut`: hardware shifts coordinates right by 2 (ignoring fractional bits)
// and advances RDRAM by `image.size()` (2 bytes/iter for 16-bit, 8 bytes/iter for 8/32-bit).
fn tlut_source(image: TextureImage, bounds: TileSize) -> Result<TlutSource, TmemWireError> {
    if bounds.low_t().integer() != bounds.high_t().integer() {
        return Err(TmemWireError::new("LoadTLUT requires a single source row"));
    }
    let first = bounds.low_s().integer();
    let last = bounds.high_s().integer();
    let span = last
        .checked_sub(first)
        .ok_or(TmemWireError::new("LoadTLUT reversed S span"))?;
    let width = u32::from(span) + 1;
    let row = u32::from(bounds.low_t().integer()) * u32::from(image.width());
    let texel_offset = row + u32::from(first);
    let (iterations, bytes_per_texel, stride) = match image.size() {
        PixelSize::Bits4 => {
            return Err(TmemWireError::new(
                "direct four-bit TMEM loads are unsupported; load through a public 16-bit form",
            ));
        }
        PixelSize::Bits8 => (width.div_ceil(8), 1u32, 8u32),
        PixelSize::Bits16 => (width, 2u32, 2u32),
        PixelSize::Bits32 => (width.div_ceil(2), 4u32, 8u32),
    };
    let entries = TlutEntryCount::try_new(iterations as u16).map_err(TmemWireError::new)?;
    let start = image.address().get() + bytes_per_texel * texel_offset;
    let end = start + stride * u32::from(entries.get());
    Ok(TlutSource { entries, start, end })
}

fn decode_load_tlut(
    w0: u32,
    w1: u32,
    layout: PhysicalMemoryLayout,
    state: &mut TmemState,
    source_identity: TmemLoadSourceIdentity,
    first_access_index: u32,
    first_operation: OperationId,
) -> Result<(TmemCommand, Vec<ResourceAccess>), TmemWireError> {
    let tile = tile_index(w1)?;
    let bounds = tile_size(w0, w1)?;
    if bounds.high_t().integer() < bounds.low_t().integer() {
        return Ok(load_no_op(tile, TmemLoadNoOpRule::LoadTileEmptyRows));
    }
    let (epoch, image, descriptor) = state
        .load_inputs(tile, layout)
        .map_err(TmemWireError::new)?;
    let TlutSource { entries, start, end } = tlut_source(image, bounds)?;
    let mut ranges = Vec::with_capacity(1);
    push_source_byte_regions(
        layout,
        u64::from(start),
        end - start,
        "LoadTLUT source range is outside installed RDRAM",
        &mut ranges,
    )?;
    let (source_plan, mut accesses) = source_accesses(
        source_identity,
        first_access_index,
        first_operation,
        ranges,
    )?;
    let kind = TmemLoadKind::Tlut { bounds, entries };
    let transfer_plan = transfer_plan(
        source_plan,
        TransferInputs {
            epoch,
            tile,
            image,
            descriptor,
            kind,
        },
        first_access_index,
        first_operation,
        &mut accesses,
    )?;
    let load = TmemLoad::new(epoch, tile, image, descriptor, kind, transfer_plan);
    state.commit_load(load, bounds);
    Ok((TmemCommand::LoadTlut(load), accesses))
}

fn load_no_op(tile: TileIndex, rule: TmemLoadNoOpRule) -> (TmemCommand, Vec<ResourceAccess>) {
    (
        TmemCommand::LoadNoOp(TmemLoadNoOp::new(tile, rule)),
        Vec::new(),
    )
}

fn source_accesses(
    identity: TmemLoadSourceIdentity,
    first_access_index: u32,
    first_operation: OperationId,
    ranges: Vec<ResourceRegion>,
) -> Result<(TmemLoadSourcePlan, Vec<ResourceAccess>), TmemWireError> {
    if ranges.is_empty() || ranges.len() > MAX_RESOURCE_ACCESSES {
        return Err(TmemWireError::new(
            "TMEM load source plan has an invalid access count",
        ));
    }
    let access_count = u16::try_from(ranges.len())
        .map_err(|_| TmemWireError::new("TMEM load source access count exceeds u16"))?;
    let total_bytes = ranges.iter().try_fold(0_u32, |total, range| {
        total
            .checked_add(range.declared_bytes())
            .ok_or(TmemWireError::new("TMEM load source byte count overflows"))
    })?;
    let mut accesses = Vec::with_capacity(ranges.len());
    for (offset, range) in ranges.into_iter().enumerate() {
        let operation = first_operation
            .get()
            .checked_add(
                u32::try_from(offset)
                    .map_err(|_| TmemWireError::new("TMEM load operation offset overflows"))?,
            )
            .ok_or(TmemWireError::new("TMEM load operation identity overflows"))?;
        accesses.push(
            ResourceAccess::try_new(
                OperationId::new(operation),
                AccessMode::Read,
                match range {
                    ResourceRegion::UnpopulatedRdram(_) => AccessPurpose::TmemUnpopulatedSource,
                    _ => AccessPurpose::TmemLoadSource,
                },
                range,
            )
            .expect("TMEM source access uses the IR-admitted mode and resource"),
        );
    }
    let source_access_identity = ResourceJournal::try_new(
        ResourceJournalLimits::try_new(accesses.len(), total_bytes)
            .expect("TMEM source plan is nonempty and already bounded"),
        accesses.clone(),
    )
    .expect("TMEM source accesses already satisfy the IR journal contract")
    .identity();
    Ok((
        TmemLoadSourcePlan::new(
            identity,
            source_access_identity,
            first_access_index,
            first_operation,
            access_count,
            total_bytes,
        ),
        accesses,
    ))
}

#[derive(Clone, Copy)]
struct TransferShape {
    layout: TmemTransferLayout,
    logical_source_bytes: u32,
    transfer_words: TmemTransferWordCount,
    undefined_padding_bytes: u32,
    words_per_row: u16,
    row_count: u16,
}

#[derive(Clone, Copy)]
struct TransferInputs {
    epoch: super::TmemLoadEpoch,
    tile: TileIndex,
    image: TextureImage,
    descriptor: TileDescriptor,
    kind: TmemLoadKind,
}

fn transfer_plan(
    source: TmemLoadSourcePlan,
    inputs: TransferInputs,
    first_access_index: u32,
    first_operation: OperationId,
    accesses: &mut Vec<ResourceAccess>,
) -> Result<TmemTransferPlan, TmemWireError> {
    let shape = transfer_shape(
        source.total_bytes(),
        inputs.image,
        inputs.descriptor,
        inputs.kind,
    )?;
    let destination_ranges =
        destination_ranges(inputs.descriptor, inputs.image.size(), inputs.kind, shape)?;
    let first_destination_access = first_access_index
        .checked_add(u32::from(source.access_count()))
        .ok_or(TmemWireError::new(
            "TMEM destination access identity overflows",
        ))?;
    let first_destination_operation = first_operation
        .get()
        .checked_add(u32::from(source.access_count()))
        .ok_or(TmemWireError::new(
            "TMEM destination operation identity overflows",
        ))?;
    if accesses
        .len()
        .checked_add(destination_ranges.len())
        .is_none_or(|count| count > MAX_RESOURCE_ACCESSES)
    {
        return Err(TmemWireError::new(
            "TMEM transfer exceeds the bounded resource-plan access count",
        ));
    }
    let total_bytes = destination_ranges.iter().try_fold(0_u32, |total, range| {
        total
            .checked_add(range.len())
            .ok_or(TmemWireError::new("TMEM destination byte count overflows"))
    })?;
    let mut destination_accesses = Vec::with_capacity(destination_ranges.len());
    for (offset, range) in destination_ranges.into_iter().enumerate() {
        let offset = u32::try_from(offset)
            .map_err(|_| TmemWireError::new("TMEM destination operation offset overflows"))?;
        let operation =
            first_destination_operation
                .checked_add(offset)
                .ok_or(TmemWireError::new(
                    "TMEM destination operation identity overflows",
                ))?;
        destination_accesses.push(
            ResourceAccess::try_new(
                OperationId::new(operation),
                AccessMode::Write,
                AccessPurpose::TmemLoadDestination,
                ResourceRegion::Tmem(range),
            )
            .expect("TMEM destination uses the IR-admitted mode and resource"),
        );
    }
    let access_count = u16::try_from(destination_accesses.len())
        .map_err(|_| TmemWireError::new("TMEM destination access count exceeds u16"))?;
    let destination_access_identity = ResourceJournal::try_new(
        ResourceJournalLimits::try_new(destination_accesses.len(), total_bytes)
            .expect("TMEM destination plan is nonempty and bounded"),
        destination_accesses.clone(),
    )
    .expect("TMEM destination accesses satisfy the IR journal contract")
    .identity();
    accesses.extend(destination_accesses);
    let destination = TmemLoadDestinationPlan::new(
        source.identity(),
        source.source_access_identity(),
        destination_access_identity,
        first_destination_access,
        OperationId::new(first_destination_operation),
        access_count,
        total_bytes,
    );
    Ok(TmemTransferPlan::new(
        source,
        destination,
        shape.logical_source_bytes,
        shape.transfer_words,
        shape.undefined_padding_bytes,
        shape.words_per_row,
        shape.row_count,
        shape.layout,
        inputs.kind,
        inputs.epoch,
        inputs.tile,
        inputs.image,
        inputs.descriptor,
    ))
}

fn transfer_shape(
    source_total_bytes: u32,
    image: TextureImage,
    descriptor: TileDescriptor,
    kind: TmemLoadKind,
) -> Result<TransferShape, TmemWireError> {
    let layout = transfer_layout(image, descriptor, kind)?;
    let (
        logical_source_bytes,
        requested_words,
        transfer_words,
        undefined_padding_bytes,
        words_per_row,
        row_count,
    ) =
        match kind {
            TmemLoadKind::Block {
                source_s,
                high_s,
                dxt,
                ..
            } => {
                // **Derived from the COMMAND, not from `source.total_bytes()`.**
                //
                // The two are equal today, and the invariant below still
                // asserts it. But the source plan is about to carry PADDED DMA
                // bytes rather than logical texel bytes -- hardware copies
                // whole 64-bit words (`rt64_rdp.cpp`'s `loadWord`: "Copy the
                // entire word", `for i in 0..8`) -- and a logical length read
                // back out of the padded plan would be circular. The Tile arm
                // below already derives its own geometry this way; this makes
                // Block match, with no behaviour change.
                //
                // Same inclusive span the decoder computes for the source
                // range (`decode_load_block`).
                let texels = LoadBlockTexelCount::from_wire(source_s, high_s)
                    .map(|texels| u32::from(texels.get().get()))
                    .map_err(|_| {
                        TmemWireError::new("LoadBlock transfer plan has a no-op span")
                    })?;
                let logical = texel_bytes(image.size(), texels)?;
                let words = logical.div_ceil(8);
                let written = words.checked_mul(8).ok_or(TmemWireError::new(
                    "LoadBlock transfer byte count overflows",
                ))?;
                let padding = written.checked_sub(logical).ok_or(TmemWireError::new(
                    "LoadBlock padding byte count underflows",
                ))?;
                // Words whose destination passes the end of TMEM are
                // dropped, not wrapped (`landed_block_words`). The source
                // plan still covers the whole DMA read.
                let landed = landed_block_words(
                    layout,
                    descriptor.line_words(),
                    dxt,
                    TmemTransferWordCount::new(words),
                )
                .map_err(TmemWireError::new)?
                .get();
                (logical, words, landed, padding, landed, 1)
            }
            TmemLoadKind::Tile { bounds } => {
                let extent = bounds.load_tile_extent().map_err(|_| {
                    TmemWireError::new("LoadTile transfer plan has a no-op extent")
                })?;
                let width = u32::from(extent.width().get());
                let rows = u32::from(extent.rows().get());
                let row_bytes = texel_bytes(image.size(), width)?;
                let words_per_row = row_bytes.div_ceil(8);
                let words = words_per_row
                    .checked_mul(rows)
                    .ok_or(TmemWireError::new("LoadTile transfer word count overflows"))?;
                let logical = row_bytes
                    .checked_mul(rows)
                    .ok_or(TmemWireError::new("LoadTile logical byte count overflows"))?;
                let written = words
                    .checked_mul(8)
                    .ok_or(TmemWireError::new("LoadTile transfer byte count overflows"))?;
                let padding = written
                    .checked_sub(logical)
                    .ok_or(TmemWireError::new("LoadTile padding byte count underflows"))?;
                (logical, words, words, padding, words_per_row, rows)
            }
            TmemLoadKind::Tlut { entries, .. } => {
                let words = u32::from(entries.get());
                let logical = words
                    .checked_mul(tlut_source_stride(image.size()))
                    .ok_or(TmemWireError::new("LoadTLUT logical byte count overflows"))?;
                (logical, words, words, 0, words, 1)
            }
        };
    // **The source plan carries what the DMA READS, and that is kind-specific.**
    //
    // Block and Tile read whole 64-bit words -- `logical` plus
    // `undefined_padding_bytes` -- because hardware copies whole words and a
    // short row tail still reads the adjacent RDRAM
    // (`rt64_rdp.cpp:369-397`'s "Copy the entire word"). TLUT is the
    // exception: it captures exactly two source bytes per entry and derives
    // the other six by quadrication, so its plan stays logical.
    let expected_source_bytes = match kind {
        TmemLoadKind::Tlut { .. } => logical_source_bytes,
        TmemLoadKind::Block { .. } | TmemLoadKind::Tile { .. } => logical_source_bytes
            .checked_add(undefined_padding_bytes)
            .ok_or(TmemWireError::new("TMEM padded source bytes overflow"))?,
    };
    if expected_source_bytes != source_total_bytes {
        return Err(TmemWireError::new(
            "TMEM transfer bytes differ from the exact source plan",
        ));
    }
    // paraLLEl-RDP `rdp_renderer.cpp` `load_tile_iteration` refuses a
    // LoadBlock whose image is wider than its tile once any word advances T
    // ("LoadBlock: VRAM bpp size is larger than tile bpp. This is
    // unsupported."): the T state then changes between the two mirrored
    // writes of one TMEM word. With no T advance it loads as a one-row tile,
    // which `MirroredLinear64` models. The test reads the words the DMA
    // moves, not the landed prefix: a dropped word still advances T there.
    // Temporary lane gap, mirrored from that refusal;
    // `fn64-render-reference` does not reject it (see `transfer_layout`).
    if let (TmemTransferLayout::MirroredLinear64, TmemLoadKind::Block { dxt, .. }) = (layout, kind)
    {
        let last_word = requested_words.saturating_sub(1);
        if (u64::from(last_word) * u64::from(dxt.get())) >> 11 != 0 {
            return Err(TmemWireError::new(
                "LoadBlock of a 32-bit image through a 16-bit load tile whose DXT advances T \
                 is unsupported (paraLLEl-RDP refuses it too)",
            ));
        }
    }
    let transfer_words = TmemTransferWordCount::new(transfer_words);
    let words_per_row = u16::try_from(words_per_row)
        .map_err(|_| TmemWireError::new("TMEM transfer row word count exceeds u16"))?;
    let row_count = u16::try_from(row_count)
        .map_err(|_| TmemWireError::new("TMEM transfer row count exceeds u16"))?;
    Ok(TransferShape {
        layout,
        logical_source_bytes,
        transfer_words,
        undefined_padding_bytes,
        words_per_row,
        row_count,
    })
}

/// Selects the transfer layout from the image AND the load tile.
///
/// **The TILE's size selects the engine.** paraLLEl-RDP `tmem_update.comp`
/// `main` (pinned 388d70f, line 566) runs `update_tmem_32` only for
/// `info.tmem_size == 3 || yuv`, and RT64 `loadTileOperation` /
/// `loadBlockOperation` key `RGBA32` on `loadTile.siz` (pinned f0728a25).
/// A 32-bit image through a 16-bit tile is therefore not a split-bank load
/// but `update_tmem_16`'s mirrored linear one.
///
/// The reference mirrors the same 32-to-16 LoadTile and single-row
/// LoadBlock transfers (`gbi/tmem.rs` `load_mirrored_rows`). For blocks
/// that advance T and other unmodeled size pairs it retains its image-size
/// policy (#329). Unsupported pairings here are temporary lane gaps.
fn transfer_layout(
    image: TextureImage,
    descriptor: TileDescriptor,
    kind: TmemLoadKind,
) -> Result<TmemTransferLayout, TmemWireError> {
    if matches!(kind, TmemLoadKind::Tlut { .. }) {
        return Ok(if descriptor.size() == PixelSize::Bits32 {
            TmemTransferLayout::SplitBanks64
        } else {
            TmemTransferLayout::Linear64
        });
    }
    // A YUV load splits each source word across the two 2 KiB halves the way
    // RGBA32 does: *N64 Programming Manual* 13.8, Figure 13.8.6 ("YUV Texel
    // Layout in Tmem") puts each texel pair's UV in low TMEM and its two Ys
    // at the same offset in high TMEM, with the same odd-row exchange as
    // Figure 13.8.7 (RGBA32). libdragon's `yuv_blitter` (`src/video/yuv.c`)
    // addresses the same split: UV from TMEM 0, Y from 2048. The byte
    // permutation lives in `map_physical_lanes`.
    if descriptor.format() == ImageFormat::Yuv && image.format() == ImageFormat::Yuv {
        if image.size() != PixelSize::Bits16 {
            return Err(TmemWireError::new(
                "YUV texture image wider or narrower than 16 bits is unsupported \
                 (temporary lane gap)",
            ));
        }
        // `SplitBankSlot::project` wraps `descriptor.tmem()` modulo 256 words
        // into each 2 KiB half, matching paraLLEl-RDP `update_tmem_32`'s
        // `(tmem_offset & 0x7ff) >> 1` and RT64 `RDP_TMEM_MASK16`.
        return Ok(TmemTransferLayout::SplitBanks64);
    }
    // From a non-YUV image the YUV split is unmodeled here. Temporary lane gap.
    if descriptor.format() == ImageFormat::Yuv {
        return Err(TmemWireError::new(
            "YUV load tile from a non-YUV texture image is unsupported: \
             its split-bank interleave is not modeled (temporary lane gap)",
        ));
    }
    match (image.size(), descriptor.size()) {
        (PixelSize::Bits32, PixelSize::Bits32) => {
            // paraLLEl `load_tile_iteration` refuses a non-RGBA 32-bit tile;
            // RT64 loads it linearly. Temporary lane gap.
            if descriptor.format() != ImageFormat::Rgba {
                return Err(TmemWireError::new(
                    "non-RGBA 32-bit load tile is unsupported (temporary lane gap)",
                ));
            }
            // `SplitBankSlot::project` wraps `descriptor.tmem()` modulo 256 words
            // into each 2 KiB half, matching paraLLEl-RDP `update_tmem_32` and RT64.
            Ok(TmemTransferLayout::SplitBanks64)
        }
        (PixelSize::Bits32, PixelSize::Bits16) => Ok(TmemTransferLayout::MirroredLinear64),
        // paraLLEl `load_tile_iteration` refuses these by name ("Loading
        // tile with Texture 32-bit and Tile 8-bit/4-bit"). Temporary lane gap.
        (PixelSize::Bits32, PixelSize::Bits4 | PixelSize::Bits8) => Err(TmemWireError::new(
            "32-bit texture image through a 4- or 8-bit load tile is unsupported \
             (temporary lane gap)",
        )),
        // A narrower image feeding the split-bank engine takes paraLLEl's
        // `vram_size == 2`/`== 1` interleaves (`update_tmem_32`, lines
        // 231-268), unmodeled here. Temporary lane gap.
        (_, PixelSize::Bits32) => Err(TmemWireError::new(
            "32-bit load tile from a narrower texture image is unsupported: \
             its split-bank interleave is not modeled (temporary lane gap)",
        )),
        _ => Ok(TmemTransferLayout::Linear64),
    }
}

fn destination_ranges(
    descriptor: TileDescriptor,
    image_size: PixelSize,
    kind: TmemLoadKind,
    shape: TransferShape,
) -> Result<Vec<TmemRange>, TmemWireError> {
    let mut ranges = Vec::new();
    for word in shape.transfer_words.indices() {
        let geometry = project_tmem_transfer_word(
            descriptor,
            image_size,
            kind,
            shape.layout,
            shape.transfer_words,
            shape.words_per_row,
            word,
        )
        .map_err(TmemWireError::new)?;
        match geometry.physical() {
            TmemTransferPhysicalWord::Linear(range) => ranges.push(range),
            TmemTransferPhysicalWord::SplitBanks { low, high } => {
                ranges.push(low);
                ranges.push(high);
            }
        }
    }
    canonical_destination_union(ranges)
}

fn canonical_destination_union(
    mut ranges: Vec<TmemRange>,
) -> Result<Vec<TmemRange>, TmemWireError> {
    ranges.sort_unstable_by_key(|range| (range.start(), range.end()));
    let mut union: Vec<TmemRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(last) = union.last_mut() {
            if range.start() <= last.end() {
                let end = last.end().max(range.end());
                *last = TmemRange::try_new(last.start(), end).map_err(|_| {
                    TmemWireError::new("canonical TMEM destination union is outside TMEM")
                })?;
                continue;
            }
        }
        union.push(range);
    }
    Ok(union)
}

fn texel_bytes(size: PixelSize, texels: u32) -> Result<u32, TmemWireError> {
    match size {
        PixelSize::Bits4 => Err(TmemWireError::new(
            "direct four-bit TMEM loads are unsupported; load through a public 16-bit form",
        )),
        size => texels
            .checked_mul(size.bytes_per_pixel().expect("non-four-bit size has bytes"))
            .ok_or(TmemWireError::new("TMEM logical byte count overflows")),
    }
}

/// The DMA source range for one transfer row, in BYTES.
///
/// **Hardware copies whole 64-bit words**, so a row whose logical texels do
/// not fill its last word still reads that word's remaining bytes from the
/// adjacent RDRAM -- verified in the pinned RT64 oracle's live loader, where
/// `loadWord` is commented "Copy the entire word" and loops `i < 8`
/// (`src/hle/rt64_rdp.cpp:369-397`), driven `wordsPerRow` times per row
/// (`:459-468`). There is no partial-tail concept and no clamp.
///
/// The byte count is therefore `words * 8`, never the logical texel span.
/// HLE requires a fully backed range. The raw path also admits rows wholly
/// in unpopulated memory. Neither accepts a partial word at the boundary.
fn source_row_range(
    layout: PhysicalMemoryLayout,
    image: TextureImage,
    first_texel: u32,
    byte_count: u32,
    context: &'static str,
) -> Result<PhysicalRange, TmemWireError> {
    let (start, end) = source_row_bounds(image, first_texel, byte_count, context)?;
    layout.range(start, end).map_err(|_| TmemWireError::new(context))
}

const EXPANDED_RDRAM_BYTES: u32 = 8 * 1024 * 1024;

fn push_source_row_regions(
    layout: PhysicalMemoryLayout,
    image: TextureImage,
    first_texel: u32,
    byte_count: u32,
    context: &'static str,
    out: &mut Vec<ResourceRegion>,
) -> Result<(), TmemWireError> {
    let bytes_per_texel = match image.size() {
        PixelSize::Bits4 => {
            return Err(TmemWireError::new(
                "direct four-bit TMEM loads are unsupported; load through a public 16-bit form",
            ));
        }
        size => size
            .bytes_per_pixel()
            .expect("only four-bit pixels are sub-byte"),
    };
    let first_byte = u64::from(first_texel)
        .checked_mul(u64::from(bytes_per_texel))
        .ok_or(TmemWireError::new("TMEM load source byte offset overflows"))?;
    let raw_start = u64::from(image.address().get())
        .checked_add(first_byte)
        .ok_or(TmemWireError::new(context))?;
    push_source_byte_regions(layout, raw_start, byte_count, context, out)
}

/// Pushes one or more contiguous `ResourceRegion`s covering `byte_count` bytes
/// from `raw_start`. On an 8 MiB expanded-RDRAM layout, a row crossing the
/// 8 MiB installed-memory boundary or wrapping across the 24-bit RDP bus
/// limit (`0x0100_0000`) splits into contiguous backed and unpopulated
/// segments modulo `0x0100_0000` (`docs/HARDWARE-AMBIGUITY.md`). Smaller
/// bounded layouts retain strict non-wrapping bounds.
fn push_source_byte_regions(
    layout: PhysicalMemoryLayout,
    raw_start: u64,
    byte_count: u32,
    context: &'static str,
    out: &mut Vec<ResourceRegion>,
) -> Result<(), TmemWireError> {
    if byte_count == 0 {
        return Err(TmemWireError::new(context));
    }
    let bus_bytes = u64::from(fn64_render_ir::RDP_PHYSICAL_ADDRESS_BYTES);
    let raw_end = raw_start
        .checked_add(u64::from(byte_count))
        .ok_or(TmemWireError::new(context))?;
    if raw_end <= bus_bytes {
        if let Ok(region) = ResourceRegion::tmem_source(layout, raw_start as u32, raw_end as u32) {
            out.push(region);
            return Ok(());
        }
    }
    if layout.bytes() != EXPANDED_RDRAM_BYTES {
        return Err(TmemWireError::new(context));
    }
    let bus_mask = fn64_render_ir::RDP_PHYSICAL_ADDRESS_BYTES - 1;
    let mut cur = (raw_start as u32) & bus_mask;
    let mut remaining = byte_count;
    while remaining > 0 {
        let boundary = if cur < EXPANDED_RDRAM_BYTES {
            EXPANDED_RDRAM_BYTES
        } else {
            fn64_render_ir::RDP_PHYSICAL_ADDRESS_BYTES
        };
        let chunk = remaining.min(boundary - cur);
        let region = ResourceRegion::tmem_source(layout, cur, cur + chunk)
            .map_err(|_| TmemWireError::new(context))?;
        out.push(region);
        cur = (cur + chunk) & bus_mask;
        remaining -= chunk;
    }
    Ok(())
}

fn source_row_bounds(
    image: TextureImage,
    first_texel: u32,
    byte_count: u32,
    context: &'static str,
) -> Result<(u32, u32), TmemWireError> {
    let bytes_per_texel = match image.size() {
        PixelSize::Bits4 => {
            return Err(TmemWireError::new(
                "direct four-bit TMEM loads are unsupported; load through a public 16-bit form",
            ));
        }
        size => size
            .bytes_per_pixel()
            .expect("only four-bit pixels are sub-byte"),
    };
    let first_byte = first_texel
        .checked_mul(bytes_per_texel)
        .ok_or(TmemWireError::new("TMEM load source byte offset overflows"))?;
    let end_byte = first_byte
        .checked_add(byte_count)
        .ok_or(TmemWireError::new("TMEM load source byte end overflows"))?;
    let start = image
        .address()
        .get()
        .checked_add(first_byte)
        .ok_or(TmemWireError::new(context))?;
    let end = image
        .address()
        .get()
        .checked_add(end_byte)
        .ok_or(TmemWireError::new(context))?;
    Ok((start, end))
}

fn tile_size(w0: u32, w1: u32) -> Result<TileSize, TmemWireError> {
    Ok(TileSize::from_wire(
        coordinate((w0 >> 12) & 0x0fff)?,
        coordinate(w0 & 0x0fff)?,
        coordinate((w1 >> 12) & 0x0fff)?,
        coordinate(w1 & 0x0fff)?,
    ))
}

fn tile_index(w1: u32) -> Result<TileIndex, TmemWireError> {
    TileIndex::try_new(((w1 >> 24) & 7) as u8).map_err(TmemWireError::new)
}

fn coordinate(raw: u32) -> Result<TileCoordinate, TmemWireError> {
    TileCoordinate::try_new(raw as u16).map_err(TmemWireError::new)
}

const fn pixel_size(raw: u32) -> PixelSize {
    match raw {
        0 => PixelSize::Bits4,
        1 => PixelSize::Bits8,
        2 => PixelSize::Bits16,
        _ => PixelSize::Bits32,
    }
}

#[cfg(test)]
mod tlut_transfer_plan_tests {
    //! Decode through the raw packet or HLE command entry points to exercise
    //! source admission, transfer geometry and HLE writes to physical TMEM.

    use fn64_render_ir::{
        AccessPurpose, CapturedGuestRead, DecodedTicket, DeferredGuestReadCapture,
        DpInterruptState, DramCommandChunk, DramCommandStream, PhysicalMemoryLayout,
        RawCommandStream, RdramResource, ResourceAccess, ResourceJournal, ResourceJournalLimits, SubmittedTicket,
        TemporalBoundary, TicketAuthoritySet, WorkloadAdmission, WorkloadPacket,
        WorkloadPacketPreflight, MAX_RESOURCE_ACCESSES,
    };

    use super::*;
    use crate::{decode_raw_dpc, RawDpcCommandKind, RawDpcDecodeError, RdpState};

    const LAYOUT_BYTES: u32 = 0x4000;
    const COMMAND_START: u32 = 0x1000;

    fn word(opcode: u8, payload: u32) -> u32 {
        u32::from(opcode) << 24 | payload
    }

    /// RGBA16 SetTextureImage: TLUT sources are always a 16-bit-per-entry
    /// palette image, which `decode_load_tlut` now explicitly requires (see
    /// `source_size_is_rejected_unless_bits16` below); `transfer_shape`
    /// always resolves `Linear64` for LoadTLUT as a result.
    fn set_texture_image(width: u32, address: u32) -> [u32; 2] {
        // format=RGBA (0), size=16-bit (2).
        [word(SET_TEXTURE_IMAGE, 2 << 19 | (width - 1)), address]
    }

    /// Like `set_texture_image`, but with an explicit wire size field (0-3,
    /// `pixel_size`'s raw encoding) for the Bits4/Bits8/Bits32 hostiles.
    fn set_texture_image_sized(size: u32, width: u32, address: u32) -> [u32; 2] {
        [word(SET_TEXTURE_IMAGE, size << 19 | (width - 1)), address]
    }

    /// Like `set_tile`, but with an explicit wire size field for the
    /// Bits4/Bits8/Bits32 destination-descriptor hostiles.
    fn set_tile_sized(size: u32, tile: u32, tmem: u32) -> [u32; 2] {
        [word(SET_TILE, size << 19 | tmem), tile << 24]
    }

    fn set_tile(tile: u32, tmem: u32) -> [u32; 2] {
        [word(SET_TILE, 2 << 19 | tmem), tile << 24]
    }

    fn load_sync() -> [u32; 2] {
        [word(LOAD_SYNC, 0), 0]
    }

    fn load_tlut(tile: u32, entries_minus_one: u32) -> [u32; 2] {
        [word(LOAD_TLUT, 0), tile << 24 | entries_minus_one << 14]
    }

    fn command_access(
        layout: PhysicalMemoryLayout,
        byte_count: u32,
        operation: u32,
    ) -> ResourceAccess {
        ResourceAccess::try_new(
            OperationId::new(operation),
            AccessMode::Read,
            AccessPurpose::CommandDecode,
            ResourceRegion::Rdram {
                resource: RdramResource::RawCommands,
                range: layout
                    .range(COMMAND_START, COMMAND_START + byte_count)
                    .unwrap(),
            },
        )
        .unwrap()
    }

    fn tmem_source_access(
        layout: PhysicalMemoryLayout,
        operation: u32,
        start: u32,
        end: u32,
    ) -> ResourceAccess {
        ResourceAccess::try_new(
            OperationId::new(operation),
            AccessMode::Read,
            AccessPurpose::TmemLoadSource,
            ResourceRegion::Rdram {
                resource: RdramResource::Buffer,
                range: layout.range(start, end).unwrap(),
            },
        )
        .unwrap()
    }

    fn submit(packet: WorkloadPacket) -> SubmittedTicket {
        let (mut queue, _, _) = TicketAuthoritySet::try_new().unwrap().into_roles();
        queue.submit(DecodedTicket::new(packet)).unwrap()
    }

    /// A command-only packet with no declared TMEM source access, for
    /// hostile fixtures whose decode is expected to reject the command
    /// before it ever reaches source-range construction (mirrors
    /// `raw_dpc::tests::packet`, used the same way there).
    fn hostile_packet(words: Vec<u32>) -> WorkloadPacket {
        let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
        let bytes = u32::try_from(words.len() * 4).unwrap();
        let command_range = layout.range(COMMAND_START, COMMAND_START + bytes).unwrap();
        let stream = RawCommandStream::Dram(
            DramCommandStream::try_new(vec![DramCommandChunk::try_new(
                command_range,
                words,
                TemporalBoundary::new(1, DpInterruptState::Clear),
                Vec::new(),
            )
            .unwrap()])
            .unwrap(),
        );
        let journal = ResourceJournal::try_new(
            ResourceJournalLimits::try_new(MAX_RESOURCE_ACCESSES, LAYOUT_BYTES).unwrap(),
            vec![command_access(layout, bytes, 0)],
        )
        .unwrap();
        WorkloadPacket::try_new(
            layout,
            WorkloadAdmission::RawDpc {
                transaction_sequence: 7,
            },
            vec![stream],
            journal,
        )
        .unwrap()
    }

    /// Mirrors `raw_dpc::tests::packet_with_tmem_sources`: this task's
    /// destination accesses are only known once decode runs, so the packet
    /// is built with a source-only journal guess, probed once, and rebuilt
    /// from the exact expected journal `decode_raw_dpc` reports back on
    /// mismatch.
    fn packet_with_tmem_sources(words: Vec<u32>, source_ranges: &[(u32, u32)]) -> WorkloadPacket {
        let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
        let bytes = u32::try_from(words.len() * 4).unwrap();
        let command_range = layout.range(COMMAND_START, COMMAND_START + bytes).unwrap();
        let stream = RawCommandStream::Dram(
            DramCommandStream::try_new(vec![DramCommandChunk::try_new(
                command_range,
                words,
                TemporalBoundary::new(1, DpInterruptState::Clear),
                Vec::new(),
            )
            .unwrap()])
            .unwrap(),
        );
        let mut accesses = vec![command_access(layout, bytes, 0)];
        accesses.extend(
            source_ranges
                .iter()
                .enumerate()
                .map(|(index, &(start, end))| {
                    tmem_source_access(layout, index as u32 + 1, start, end)
                }),
        );
        let finalize = |accesses: Vec<ResourceAccess>| {
            let declared = accesses
                .iter()
                .map(|access| access.region().declared_bytes())
                .sum::<u32>();
            let journal = ResourceJournal::try_new(
                ResourceJournalLimits::try_new(MAX_RESOURCE_ACCESSES, declared.max(1)).unwrap(),
                accesses,
            )
            .unwrap();
            let preflight = WorkloadPacketPreflight::try_new(
                layout,
                WorkloadAdmission::RawDpc {
                    transaction_sequence: 7,
                },
                vec![stream.clone()],
                journal,
            )
            .unwrap();
            let capture = DeferredGuestReadCapture::new(
                preflight
                    .guest_read_plan()
                    .reads()
                    .iter()
                    .map(|read| {
                        CapturedGuestRead::try_new(
                            *read,
                            vec![read.operation().get() as u8; read.range().len() as usize],
                        )
                        .unwrap()
                    })
                    .collect(),
            );
            preflight.finalize(capture).unwrap()
        };
        let probe = finalize(accesses.clone());
        let final_accesses = match decode_raw_dpc(submit(probe), &RdpState::default()) {
            Err(RawDpcDecodeError::JournalMismatch { expected, .. }) => expected.into_vec(),
            Ok(_) => accesses,
            Err(error) => {
                panic!("TMEM packet planning probe failed before journal comparison: {error}")
            }
        };
        finalize(final_accesses)
    }

    fn decode_tlut(
        tmem_base: u32,
        entries: u16,
        source_range: (u32, u32),
    ) -> Result<TmemLoad, RawDpcDecodeError> {
        let mut words = Vec::new();
        words.extend(set_texture_image(1, 0x300));
        words.extend(set_tile_sized(0, 7, tmem_base));
        words.extend(load_sync());
        words.extend(load_tlut(7, u32::from(entries) - 1));
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(words, &[source_range])),
            &RdpState::default(),
        )?;
        let RawDpcCommandKind::LoadTlut(load) = decoded.commands()[3].kind() else {
            panic!("expected LoadTLUT");
        };
        Ok(load)
    }

    #[test]
    fn unbacked_texture_image_empty_loads_and_failed_reads_leave_hle_state_intact() {
        for bytes in [LAYOUT_BYTES, 0x0080_0000] {
            assert_unbacked_hle_loads_decline(bytes);
        }
    }

    fn assert_unbacked_hle_loads_decline(bytes: u32) {
        let layout = PhysicalMemoryLayout::try_new(bytes).unwrap();
        let mut state = TmemState::default();
        let command = |state: &mut TmemState, [w0, w1]: [u32; 2]| {
            decode_tmem_command_for_hle((w0 >> 24) as u8, w0, w1, layout, state)
        };
        command(&mut state, set_texture_image(8, bytes)).unwrap();
        command(&mut state, set_tile(7, 256)).unwrap();
        command(&mut state, load_sync()).unwrap();
        let before = state.clone();
        for (opcode, empty) in [(LOAD_BLOCK, 1 << 12), (LOAD_TILE, 4)] {
            assert!(command(&mut state, [word(opcode, empty), 7 << 24]).unwrap().is_none());
            assert_eq!(state, before);
        }
        for opcode in [LOAD_BLOCK, LOAD_TILE, LOAD_TLUT] {
            assert!(command(&mut state, [word(opcode, 0), 7 << 24]).is_err());
            assert_eq!(state, before);
        }
        let larger = PhysicalMemoryLayout::try_new(bytes + 0x1000).unwrap();
        assert!(state.load_inputs(TileIndex::try_new(7).unwrap(), larger)
            .unwrap_err().contains("layout differs"));
    }

    #[test]
    fn hle_load_tlut_nonzero_sl_checks_the_shifted_span_before_commit() {
        let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
        let mut state = TmemState::default();
        let cmd = |state: &mut TmemState, [w0, w1]: [u32; 2]| {
            decode_tmem_command_for_hle((w0 >> 24) as u8, w0, w1, layout, state)
        };
        cmd(&mut state, set_tile(7, 256)).unwrap();
        cmd(&mut state, set_texture_image(3, LAYOUT_BYTES - 28)).unwrap();
        let before = state.clone();
        let tlut = |sh: u32| [word(LOAD_TLUT, 4 << 14 | 8), 7 << 24 | sh << 14 | 8];
        assert!(cmd(&mut state, tlut(8)).is_err());
        assert_eq!(state, before);
        let load = cmd(&mut state, tlut(7)).unwrap().unwrap();
        assert_eq!(load.source_ranges, [layout.range(LAYOUT_BYTES - 8, LAYOUT_BYTES).unwrap()]);
        assert_eq!(load.transfer_words.get(), 4);
    }

    #[test]
    fn hle_set_texture_image_masks_the_bus_but_checks_the_full_tlut_read() {
        let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
        let mut state = TmemState::default();
        let mut command = |[w0, w1]: [u32; 2]| {
            decode_tmem_command_for_hle((w0 >> 24) as u8, w0, w1, layout, &mut state)
        };
        command(set_tile(7, 256)).unwrap();
        command(set_texture_image(1, 0x0380_0000)).unwrap();
        assert_eq!(
            command(load_tlut(7, 0)).unwrap_err().reason(),
            "LoadTlut source exceeds RDRAM"
        );
        command(set_texture_image(1, 0xff00_3ffe)).unwrap();
        let load = command(load_tlut(7, 0)).unwrap().unwrap();
        assert_eq!(load.source_ranges, [layout.range(0x3ffe, 0x4000).unwrap()]);
        assert_eq!(
            command(load_tlut(7, 1)).unwrap_err().reason(),
            "LoadTlut source exceeds RDRAM"
        );
    }

    #[test]
    fn minimum_single_entry_produces_one_destination_word() {
        let load = decode_tlut(256, 1, (0x300, 0x302)).unwrap();
        let plan = load
            .transfer_plan();
        assert_eq!(plan.transfer_words(), crate::tmem::TmemTransferWordCount::new(1));
        assert_eq!(plan.logical_source_bytes(), 2);
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 256);
        assert_eq!(plan.undefined_padding_bytes(), 0);
        // 8 destination bytes are defined content (quadrication), but only
        // the entry's 2 real bytes are *captured* source bytes.
        assert_eq!(plan.defined_source_byte_mask(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 0x03);
    }

    #[test]
    fn tlut_entry_count_is_bounded_by_the_wire_span() {
        assert!(TlutEntryCount::try_new(0).is_err());
        assert_eq!(TlutEntryCount::try_new(1024).unwrap().get(), 1024);
        assert!(TlutEntryCount::try_new(1025).is_err());
    }

    #[test]
    fn hle_tlut_two_passes_keep_the_last_entry_in_every_bank() {
        use crate::tmem::{PhysicalTmemState, TmemByteSource};

        let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
        let mut state = TmemState::default();
        let mut cmd = |[w0, w1]: [u32; 2]| {
            decode_tmem_command_for_hle((w0 >> 24) as u8, w0, w1, layout, &mut state)
        };
        let base = LAYOUT_BYTES - 2048;
        cmd(set_tile_sized(0, 7, 256)).unwrap();
        cmd(set_texture_image(1, base)).unwrap();
        let load = cmd(load_tlut(7, 1023)).unwrap().unwrap();
        assert_eq!(load.source_ranges, [layout.range(base, LAYOUT_BYTES).unwrap()]);
        let mut shadow = PhysicalTmemState::try_new().unwrap().snapshot_for_hle();
        let mut next = 0u16;
        shadow.apply_load(&load, |address, bytes| {
            assert_eq!(address, base + 2 * u32::from(next));
            bytes.copy_from_slice(&next.to_be_bytes());
            next += 1;
            true
        }).unwrap();
        assert_eq!(next, 1024);
        // The second pass writes 512..767 high, then 768..1023 low.
        for word in 0..512u16 {
            let entry = if word < 256 { 768 + word } else { 256 + word };
            for lane in 0..8 {
                let expected = entry.to_be_bytes()[usize::from(lane % 2)];
                assert_eq!(shadow.valid_byte(word * 8 + lane), Some(expected));
            }
        }
    }

    #[test]
    fn palette_sized_load_fills_the_high_bank_without_overflow() {
        let load = decode_tlut(256, 256, (0x300, 0x500)).unwrap();
        let plan = load
            .transfer_plan();
        assert_eq!(plan.transfer_words(), crate::tmem::TmemTransferWordCount::new(256));
        assert_eq!(plan.logical_source_bytes(), 512);
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 256);
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(255)).unwrap(), 511);
        for word in 0..256 {
            assert_eq!(plan.defined_source_byte_mask(crate::tmem::TmemTransferWordIndex::new(word)).unwrap(), 0x03);
        }
    }

    #[test]
    fn destination_base_at_the_exact_256_boundary_is_accepted() {
        let load = decode_tlut(256, 4, (0x300, 0x308)).unwrap();
        let _ = load.transfer_plan().destination();
    }

    #[test]
    fn destination_word_near_tmem_top_wraps_to_word_zero() {
        // tmem=511, entries=2: 511 + 1 exceeds the 512-word space.
        // M4.3.1c: the destination wraps across the full 512-word TMEM
        // domain (`project_tlut_full_domain_word`'s `& 0x01ff` mask,
        // matching this repository's own `write_tlut` full-4-KiB-byte-mask
        // precedent and the pinned RT64 reference), landing at word 0 --
        // not word 256, which M4.3.1b's now-superseded high-bank-only
        // projection produced. See `project_tlut_full_domain_word`'s doc
        // comment: this is RT64/reference parity policy, not a proven
        // silicon fact.
        let load = decode_tlut(511, 2, (0x300, 0x304)).unwrap();
        let plan = load.transfer_plan();
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 511);
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(1)).unwrap(), 0);
    }

    #[test]
    fn destination_base_at_literal_256_stays_at_256() {
        let load = decode_tlut(256, 1, (0x300, 0x302)).unwrap();
        let plan = load.transfer_plan();
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 256);
    }

    #[test]
    fn destination_base_511_plus_one_entry_wraps_to_word_zero() {
        // M4.3.1c: base 511 followed by one more entry wraps to word 0
        // (full 512-word domain wrap), not word 256 (M4.3.1b's superseded
        // high-bank-only wrap). See `project_tlut_full_domain_word`.
        let load = decode_tlut(511, 1, (0x300, 0x302)).unwrap();
        let plan = load.transfer_plan();
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 511);

        let load = decode_tlut(511, 2, (0x300, 0x304)).unwrap();
        let plan = load.transfer_plan();
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 511);
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(1)).unwrap(), 0);
    }

    #[test]
    fn full_256_entry_high_bank_coverage_never_wraps_within_capacity() {
        let load = decode_tlut(256, 256, (0x300, 0x500)).unwrap();
        let plan = load.transfer_plan();
        for word in 0..256u16 {
            let destination = plan.destination_word(crate::tmem::TmemTransferWordIndex::new(u32::from(word))).unwrap();
            assert!(
                (256..512).contains(&destination),
                "TLUT destination word {destination} at entry {word} escaped the high bank"
            );
        }
        // Base 256 with 256 entries exactly fills 256..512: entry 255 (the
        // last real entry in this load) lands at word 511, the top of TMEM,
        // with no wrap -- a 256th entry beyond this load's declared count
        // would be the one that wraps, back to word 0 under the full-domain
        // projection (see `destination_base_511_plus_one_entry_wraps_to_word_zero`).
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 256);
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(255)).unwrap(), 511);
    }

    #[test]
    fn base_511_word_511_then_word_0_boundary_is_literal() {
        // Regression for the exact bug this task repairs: base=511 with 2
        // entries must produce destination word 511 for entry 0 and word 0
        // for entry 1 -- the literal 511-then-0 boundary crossing, per the
        // RT64/`write_tlut` full-4096-byte-domain wrap policy this task
        // adopts (see `project_tlut_full_domain_word`'s doc comment).
        let load = decode_tlut(511, 2, (0x300, 0x304)).unwrap();
        let plan = load.transfer_plan();
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 511);
        assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(1)).unwrap(), 0);
    }

    #[test]
    fn destination_ranges_are_disjoint_sorted_and_word_aligned() {
        let load = decode_tlut(256, 16, (0x300, 0x320)).unwrap();
        let plan = load.transfer_plan();
        for word in 0..16u16 {
            match plan.physical_word(crate::tmem::TmemTransferWordIndex::new(u32::from(word))).unwrap() {
                TmemTransferPhysicalWord::Linear(range) => {
                    let expected_start = (256 + u32::from(word)) * 8;
                    assert_eq!(range.start(), expected_start);
                    assert_eq!(range.end(), expected_start + 8);
                }
                TmemTransferPhysicalWord::SplitBanks { .. } => {
                    panic!("LoadTLUT destination is always linear, never split-banks")
                }
            }
        }
    }

    #[test]
    fn destination_accesses_are_purpose_tagged_and_disjoint_from_source() {
        let load = decode_tlut(256, 4, (0x300, 0x308)).unwrap();
        let plan = load.transfer_plan();
        assert_eq!(plan.destination().access_count(), 1);
        assert_eq!(plan.destination().total_bytes(), 32);
    }

    #[test]
    fn source_plan_and_transfer_plan_agree_on_total_bytes() {
        let load = decode_tlut(256, 16, (0x300, 0x320)).unwrap();
        let plan = load.transfer_plan();
        assert_eq!(plan.source().total_bytes(), plan.logical_source_bytes());
        assert_eq!(plan.source().total_bytes(), 32);
    }

    #[test]
    fn no_source_tail_spill_every_destination_byte_is_defined_content() {
        // Hostile per the task: a naive Block/Tile-style `div_ceil(8)`
        // padding calculation would treat 6 of every 8 destination bytes as
        // "undefined tail" since TLUT entries are 2 source bytes per 8-byte
        // destination word. Quadrication means all 8 destination bytes are
        // real, defined TMEM content -- `undefined_padding_bytes` regresses
        // that. `defined_source_byte_mask` is a distinct, narrower fact: only
        // the entry's 2 real *captured* source bytes (`0x03`), not the 6
        // quadricated copies -- this regresses that distinction too, so a
        // regression to either the old wrong padding count or a wrongly
        // widened mask is caught here.
        let load = decode_tlut(256, 3, (0x300, 0x306)).unwrap();
        let plan = load.transfer_plan();
        assert_eq!(plan.transfer_words(), crate::tmem::TmemTransferWordCount::new(3));
        assert_eq!(plan.written_bytes(), 24);
        assert_eq!(plan.logical_source_bytes(), 6);
        assert_eq!(plan.undefined_padding_bytes(), 0);
        for word in 0..3u16 {
            assert_eq!(plan.defined_source_byte_mask(crate::tmem::TmemTransferWordIndex::new(u32::from(word))).unwrap(), 0x03);
        }
    }

    #[test]
    fn destination_mask_is_0xff_while_source_mask_stays_0x03() {
        // M4.3.1b: the plan-level source/destination mask split this task
        // adds. `defined_source_byte_mask` names captured source bytes only
        // (0x03, unchanged by this task); `defined_destination_byte_mask` is
        // the new, distinct fact that every one of the 8 destination bytes is
        // defined quadricated content (0xff) -- not the 2-bit source prefix a
        // naive "destination follows source" assumption would report.
        let load = decode_tlut(256, 3, (0x300, 0x306)).unwrap();
        let plan = load.transfer_plan();
        for word in 0..3u16 {
            assert_eq!(plan.defined_source_byte_mask(crate::tmem::TmemTransferWordIndex::new(u32::from(word))).unwrap(), 0x03);
            assert_eq!(plan.defined_destination_byte_mask(crate::tmem::TmemTransferWordIndex::new(u32::from(word))).unwrap(), 0xff);
        }
    }

    #[test]
    fn logical_source_offset_is_sequential_two_bytes_per_entry() {
        let load = decode_tlut(256, 4, (0x300, 0x308)).unwrap();
        let plan = load.transfer_plan();
        assert_eq!(plan.logical_source_offset(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 0);
        assert_eq!(plan.logical_source_offset(crate::tmem::TmemTransferWordIndex::new(1)).unwrap(), 2);
        assert_eq!(plan.logical_source_offset(crate::tmem::TmemTransferWordIndex::new(2)).unwrap(), 4);
        assert_eq!(plan.logical_source_offset(crate::tmem::TmemTransferWordIndex::new(3)).unwrap(), 6);
    }

    #[test]
    fn no_odd_row_bank_exchange_for_tlut() {
        let load = decode_tlut(256, 4, (0x300, 0x308)).unwrap();
        let plan = load.transfer_plan();
        for word in 0..4u16 {
            assert!(!plan.word_uses_odd_row_exchange(crate::tmem::TmemTransferWordIndex::new(u32::from(word))).unwrap());
            assert_eq!(plan.row_advance_for_word(crate::tmem::TmemTransferWordIndex::new(u32::from(word))).unwrap(), word);
        }
    }

    #[test]
    fn fractional_tlut_coordinates_stay_rejected() {
        let base = || {
            let mut words = Vec::new();
            words.extend(set_texture_image(1, 0x300));
            words.extend(set_tile(7, 256));
            words.extend(load_sync());
            words
        };

        let mut low_s = base();
        low_s.extend([word(LOAD_TLUT, 1 << 12), 7 << 24]);
        assert!(decode_raw_dpc(submit(hostile_packet(low_s)), &RdpState::default()).is_err());

        let mut low_t = base();
        low_t.extend([word(LOAD_TLUT, 1), 7 << 24]);
        assert!(decode_raw_dpc(submit(hostile_packet(low_t)), &RdpState::default()).is_err());

        let mut count_fraction = base();
        count_fraction.extend([word(LOAD_TLUT, 0), 7 << 24 | 1 << 12]);
        assert!(
            decode_raw_dpc(submit(hostile_packet(count_fraction)), &RdpState::default()).is_err()
        );

        let mut high_t = base();
        high_t.extend([word(LOAD_TLUT, 0), 7 << 24 | 1]);
        assert!(decode_raw_dpc(submit(hostile_packet(high_t)), &RdpState::default()).is_err());
    }

    #[test]
    fn a_source_descriptor_whose_declared_entry_count_reads_past_installed_rdram_is_rejected() {
        // Width is the row stride. Even the last entry of a long transfer
        // must fit, including when its destination was already written.
        let mut words = Vec::new();
        words.extend(set_texture_image(1, LAYOUT_BYTES - 2047));
        words.extend(set_tile(7, 256));
        words.extend(load_sync());
        words.extend(load_tlut(7, 1023));
        assert!(matches!(
            decode_raw_dpc(submit(hostile_packet(words)), &RdpState::default()),
            Err(RawDpcDecodeError::InvalidCommand { reason, .. })
                if reason.contains("LoadTLUT source range")
        ));
    }

    #[test]
    fn load_tile_admits_high_s_beyond_texture_image_stride_within_rdram() {
        // World Tour issues LoadTile with `high_s >= image.width()` using
        // `SetTextureImage.width` purely as row stride, matching hardware and
        // `fn64-render-reference`. It must decode cleanly when every row's
        // padded read stays inside installed RDRAM, and still reject when
        // reading past installed RDRAM.
        let mut words = Vec::new();
        words.extend(set_texture_image(4, 0x300));
        words.extend(set_tile(7, 0));
        words.extend(load_sync());
        // LoadTile tile 7: low_s=0, low_t=0, high_s=7 (> stride 4), high_t=1.
        // Row 0 reads 0x300..0x310; row 1 advances by stride 4 (8 bytes) -> 0x308..0x318.
        words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (1 * 4)]);
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(words, &[(0x300, 0x310), (0x308, 0x318)])),
            &RdpState::default(),
        )
        .expect("LoadTile with high_s >= image.width() within RDRAM must be admitted");
        let RawDpcCommandKind::LoadTile(load) = decoded.commands()[3].kind() else {
            panic!("expected LoadTile");
        };
        assert_eq!(load.source_plan().access_count(), 2);
        assert_eq!(load.source_plan().total_bytes(), 32);

        let mut oob = Vec::new();
        oob.extend(set_texture_image(4, LAYOUT_BYTES - 8));
        oob.extend(set_tile(7, 0));
        oob.extend(load_sync());
        oob.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (1 * 4)]);
        assert!(
            decode_raw_dpc(submit(hostile_packet(oob)), &RdpState::default()).is_err(),
            "LoadTile reading past installed RDRAM must still be rejected"
        );
    }

    #[test]
    fn destination_below_high_tmem_stays_rejected_before_this_tasks_code_runs() {
        let mut words = Vec::new();
        words.extend(set_texture_image(1, 0x300));
        words.extend(set_tile(7, 255));
        words.extend(load_sync());
        words.extend(load_tlut(7, 0));
        assert!(decode_raw_dpc(submit(hostile_packet(words)), &RdpState::default()).is_err());
    }

    #[test]
    fn source_size_is_rejected_unless_bits16() {
        // Public libultra `gbi.h` `gDPLoadTLUTCmd` always programs a 16-bit
        // SetTextureImage; every other wire size (4/8/32-bit, encodings
        // 0/1/3) must be rejected explicitly rather than silently mis-sized
        // by `transfer_shape`'s `entries.get() * 2` byte math.
        for size in [0_u32, 1, 3] {
            let mut words = Vec::new();
            words.extend(set_texture_image_sized(size, 1, 0x300));
            words.extend(set_tile(7, 256));
            words.extend(load_sync());
            words.extend(load_tlut(7, 0));
            assert!(
                decode_raw_dpc(submit(hostile_packet(words)), &RdpState::default()).is_err(),
                "SetTextureImage size encoding {size} must be rejected for LoadTLUT"
            );
        }
    }

    #[test]
    fn descriptor_size_is_rejected_unless_bits16() {
        // The admitted TLUT load descriptor (`SetTile`'s size field) must
        // independently match the public macro's 16-bit assumption -- a
        // 16-bit source image paired with a differently sized destination
        // tile descriptor is rejected too, not just a mismatched source.
        for size in [0_u32, 1, 3] {
            let mut words = Vec::new();
            words.extend(set_texture_image(1, 0x300));
            words.extend(set_tile_sized(size, 7, 256));
            words.extend(load_sync());
            words.extend(load_tlut(7, 0));
            assert!(
                decode_raw_dpc(submit(hostile_packet(words)), &RdpState::default()).is_err(),
                "SetTile size encoding {size} must be rejected for LoadTLUT"
            );
        }
    }

    #[test]
    fn back_to_back_loads_to_overlapping_destinations_each_produce_independent_plans() {
        // Two LoadTLUTs to overlapping destination word ranges in one
        // packet: each command's own transfer plan is independently exact
        // (physical-TMEM overlap resolution is M4.3.2's transaction
        // machinery, not this task's).
        let mut words = Vec::new();
        words.extend(set_texture_image(1, 0x300));
        words.extend(set_tile(7, 256));
        words.extend(load_sync());
        words.extend(load_tlut(7, 3));
        words.extend(load_sync());
        words.extend(load_tlut(7, 1));
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(
                words,
                &[(0x300, 0x308), (0x300, 0x304)],
            )),
            &RdpState::default(),
        )
        .unwrap();
        let RawDpcCommandKind::LoadTlut(first) = decoded.commands()[3].kind() else {
            panic!("expected first LoadTLUT");
        };
        let RawDpcCommandKind::LoadTlut(second) = decoded.commands()[5].kind() else {
            panic!("expected second LoadTLUT");
        };
        let first_plan = first.transfer_plan();
        let second_plan = second.transfer_plan();
        assert_eq!(first_plan.transfer_words(), crate::tmem::TmemTransferWordCount::new(4));
        assert_eq!(second_plan.transfer_words(), crate::tmem::TmemTransferWordCount::new(2));
        assert_eq!(first_plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 256);
        assert_eq!(second_plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 256);
    }

    #[test]
    fn split_bank_tmem_load_aliases_high_half_base_for_rgba32_and_yuv() {
        // RGBA32 LoadBlock at tmem=384 (aliases to 128) and LoadTile at tmem=256 (aliases to 0),
        // plus YUV16 LoadTile at tmem=256.
        let mut block_words = Vec::new();
        block_words.extend(set_texture_image_sized(3, 1, 0x300));
        block_words.extend(set_tile_sized(3, 7, 384));
        block_words.extend(load_sync());
        // 4 RGBA32 texels = 2 64-bit source words (16 bytes), dxt = 256.
        block_words.extend([word(LOAD_BLOCK, 0), (7 << 24) | (3 << 12) | 256]);
        let decoded_block = decode_raw_dpc(
            submit(packet_with_tmem_sources(block_words, &[(0x300, 0x310)])),
            &RdpState::default(),
        )
        .expect("RGBA32 LoadBlock with tmem=384 must alias into the 2 KiB halves");
        let RawDpcCommandKind::LoadBlock(load_b) = decoded_block.commands()[3].kind() else {
            panic!("expected LoadBlock");
        };
        assert_eq!(
            load_b
                .transfer_plan()
                .destination_word(crate::tmem::TmemTransferWordIndex::new(0))
                .unwrap(),
            128
        );

        let mut tile_words = Vec::new();
        tile_words.extend(set_texture_image_sized(3, 4, 0x300));
        tile_words.extend([word(SET_TILE, (3 << 19) | (2 << 9) | 256), 7 << 24]);
        tile_words.extend(load_sync());
        tile_words.extend([word(LOAD_TILE, 0), (7 << 24) | ((3 * 4) << 12) | (1 * 4)]);
        let decoded_tile = decode_raw_dpc(
            submit(packet_with_tmem_sources(
                tile_words,
                &[(0x300, 0x310), (0x310, 0x320)],
            )),
            &RdpState::default(),
        )
        .expect("RGBA32 LoadTile with tmem=256 must alias to word 0");
        let RawDpcCommandKind::LoadTile(load_t) = decoded_tile.commands()[3].kind() else {
            panic!("expected LoadTile");
        };
        assert_eq!(
            load_t
                .transfer_plan()
                .destination_word(crate::tmem::TmemTransferWordIndex::new(0))
                .unwrap(),
            0
        );

        // YUV16 (fmt=1, siz=2) LoadTile at tmem=256.
        let mut yuv_words = Vec::new();
        yuv_words.extend([word(SET_TEXTURE_IMAGE, (1 << 21) | (2 << 19) | 3), 0x300]);
        yuv_words.extend([
            word(SET_TILE, (1 << 21) | (2 << 19) | (1 << 9) | 256),
            7 << 24,
        ]);
        yuv_words.extend(load_sync());
        yuv_words.extend([word(LOAD_TILE, 0), (7 << 24) | ((3 * 4) << 12)]);
        let decoded_yuv = decode_raw_dpc(
            submit(packet_with_tmem_sources(yuv_words, &[(0x300, 0x308)])),
            &RdpState::default(),
        )
        .expect("YUV16 LoadTile with tmem=256 must alias to word 0");
        let RawDpcCommandKind::LoadTile(load_y) = decoded_yuv.commands()[3].kind() else {
            panic!("expected LoadTile");
        };
        assert_eq!(
            load_y
                .transfer_plan()
                .destination_word(crate::tmem::TmemTransferWordIndex::new(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn hw3b_load_tlut_admits_all_twelve_image_and_tile_size_pairs_with_hardware_strides() {
        for image_siz in [1u32, 2, 3] {
            for tile_siz in [0u32, 1, 2, 3] {
                let mut words = Vec::new();
                words.extend(set_texture_image_sized(image_siz, 4, 0x300));
                // Base tmem=16 (< 256 low TMEM) and non-zero fractional SL/SH bits (| 3).
                words.extend([word(SET_TILE, (tile_siz << 19) | 16), 7 << 24]);
                words.extend(load_sync());
                // SL = 0 (with frac 3), SH = 15*4 + 3 = 63 -> width = 16 (>= 2 iterations for 8b/16b/32b).
                words.extend([
                    word(LOAD_TLUT, (3 << 12) | 3),
                    (7 << 24) | (((15 << 2) | 3) << 12) | 3,
                ]);
                let source_len = 128u32;
                let decoded = decode_raw_dpc(
                    submit(packet_with_tmem_sources(
                        words,
                        &[(0x300, 0x300 + source_len)],
                    )),
                    &RdpState::default(),
                )
                .unwrap_or_else(|e| {
                    panic!("LoadTLUT image_siz={image_siz} tile_siz={tile_siz} failed: {e}")
                });
                let RawDpcCommandKind::LoadTlut(load) = decoded.commands()[3].kind() else {
                    panic!("expected LoadTlut");
                };
                let plan = load.transfer_plan();
                // Hardware word advance for word index 1: `2^(min(tile_siz, 2) - image_siz + 2)`,
                // or `0` for mirrored `(32b image, 4b tile)` where `word >> 1 == 0`.
                let t = tile_siz.min(2) as i32;
                let v = image_siz as i32;
                let diff = t - v + 2;
                let word1_offset: u16 = if diff < 0 { 0 } else { 1u16 << diff };
                assert_eq!(
                    plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0))
                        .unwrap(),
                    16,
                    "entry 0 base for image_siz={image_siz} tile_siz={tile_siz}"
                );
                let expected_w1 = if tile_siz == 3 {
                    (16 + word1_offset) & 0xff
                } else {
                    (16 + word1_offset) & 0x1ff
                };
                assert_eq!(
                    plan.destination_word(crate::tmem::TmemTransferWordIndex::new(1))
                        .unwrap(),
                    expected_w1,
                    "entry 1 stride for image_siz={image_siz} tile_siz={tile_siz}"
                );
                let phys0 = plan
                    .physical_word(crate::tmem::TmemTransferWordIndex::new(0))
                    .unwrap();
                assert_eq!(
                    matches!(phys0, TmemTransferPhysicalWord::SplitBanks { .. }),
                    tile_siz == 3,
                    "Bits32 tile must use split-bank physical word (image_siz={image_siz} tile_siz={tile_siz})"
                );
            }
        }
    }
}
