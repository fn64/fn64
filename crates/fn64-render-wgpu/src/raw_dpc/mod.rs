//! Bounded decoding for the first admitted raw-DPC command subset.
//!
//! `SetConvert`, `SetKeyR`, and `SetKeyGB` latch their wire fields into
//! durable RDP state through the packet delta. Fragment input admission is
//! independent of these setup writes.

mod production_adapter;
#[cfg(test)]
mod s10_5_properties;
mod texture_rectangle;
mod triangle;
mod triangle_draw_data;
pub(crate) mod triangle_span;
mod triangle_vertices;

#[cfg(all(test, feature = "host-gpu-tests"))]
pub(crate) use production_adapter::push_decoded_raw_dpc;
pub(crate) use production_adapter::push_planning_decoded_raw_dpc;
pub use texture_rectangle::{
    texture_rectangle_vertices, RawTextureRectangle, TextureRectangleVertex,
};
pub(crate) use triangle::{triangle_word_count, TriangleFlags};
pub use triangle::{RawTriangle, TriangleDecodeError};
pub use triangle_draw_data::{
    bound_tile_index, neutral_vertex_to_raster_vertex, tmem_load_tile_size, RetrievedTriangleDraw,
};
pub use triangle_vertices::{decode_triangle_vertices, TriangleVertex, TriangleVertices};

use core::fmt;

use fn64_render::raw_rdp_command_width;
use fn64_render_ir::{
    AccessMode, AccessPurpose, DmemRange, FullSyncOccurrence, OperationId, RawCommandStream,
    RawStreamIdentity, RdramResource, ResourceAccess, ResourceJournal, ResourceJournalLimits,
    ResourceRegion, SubmittedTicket, ValidationError, WorkloadAdmission, WorkloadIdentity,
    MAX_RESOURCE_ACCESSES,
};

use crate::combiner::CombineParams;
#[cfg(test)]
use crate::state::StagedRdpState;
use crate::state::{
    Color4, ColorImage, CycleType, FillColor, ImageFormat, OtherMode, PixelSize, PrimColor,
    PrimDepth, RdpState, RdpStateDelta, SetConvertState, SetKeyGbState, SetKeyRState, ZImage,
};
use crate::tmem::{
    decode_tmem_command, TmemCommand, TmemLoad, TmemLoadContract, TmemLoadEpoch,
    TmemLoadSourceIdentity, TmemLoadSourcePlan, TmemSourcePlanStart, TmemTransferPlan,
    TmemTransferWord, LOAD_BLOCK, LOAD_SYNC, LOAD_TILE, LOAD_TLUT, SET_TEXTURE_IMAGE, SET_TILE,
    SET_TILE_SIZE,
};

const SET_OTHER_MODE: u8 = 0x2f;
// SGI RDP Command Summary, tables 28–30.
const SET_KEY_GB: u8 = 0x2a;
const SET_KEY_R: u8 = 0x2b;
const SET_CONVERT: u8 = 0x2c;
/// `G_SETSCISSOR` (`0xED`, as
/// `crates/fn64-render-reference/src/gbi/wire.rs`'s `G_SETSCISSOR` already
/// spells it); public SGI *RDP Command Summary* "Set Scissor". Admitted as
/// tracked state only -- see [`RawDpcCommandKind::SetScissor`].
const SET_SCISSOR: u8 = 0xed & 0x3f;
const SET_COLOR_IMAGE: u8 = 0x3f;
/// The depth-buffer binder. **Two wire opcodes decode to this same masked
/// value**: `G_SETZIMG` (`0xfe`, public SGI *RDP Command Summary* "Set Z
/// Image") and `G_SETMASKIMG` (`0x3e`, "Set Mask Image"). Both mask to
/// `0x3e` under `& 0x3f`, and angrylion binds the z-buffer base address on
/// either (`rdp_set_depth_image` / `rdp_set_mask_image` both do
/// `zb_address = args[1] & 0x00ffffff`), so a single dispatch arm honours
/// both -- exactly what `gen-zbuffer-setmaskimage-binds-z-image` probes.
const SET_Z_IMAGE: u8 = 0xfe & 0x3f;
const SET_FILL_COLOR: u8 = 0x37;
const FILL_RECTANGLE: u8 = 0x36;
const FULL_SYNC: u8 = 0x29;
/// `G_RDPPIPESYNC` (`0xe7`, `crates/fn64-render-reference/src/gbi/wire.rs`'s
/// `G_RDPPIPESYNC`); public SGI *RDP Command Summary* "Sync Pipe". WM2000's
/// most-issued rejected command: 20,800 occurrences, 14.6% of its whole
/// stream (`docs/rt64/RT64-WM2000-CENSUS.md` §3).
const SYNC_PIPE: u8 = 0xe7 & 0x3f;
/// `G_RDPTILESYNC` (`0xe8`); public SGI *RDP Command Summary* "Sync Tile".
/// 1,808 occurrences in the same census.
const SYNC_TILE: u8 = 0xe8 & 0x3f;
/// The id WM2000 writes to end a submission (`0xdf`, the GBI's `G_ENDDL`,
/// masked to its command bits). Not an assigned RDP command: it is carved
/// out of the otherwise-rejected `0x10..=0x23` block by
/// `fn64_render::raw_rdp_command_width`'s `RDP_STREAM_TERMINATOR_NOOP`,
/// whose doc carries the measurement and the narrow-widening argument.
///
/// This decoder is length-delimited, so it needs to tolerate a terminator,
/// never to act on one -- hence `NoOp` rather than an early `break`. A
/// `break` here would silently discard every command after the first
/// terminator in a coalesced stream.
const STREAM_TERMINATOR: u8 = 0xdf & 0x3f;
/// `G_TEXRECT` (`texrectLLE`, opcode `0x24`); public SGI *RDP Command
/// Summary* "Texture Rectangle".
const TEXRECT: u8 = 0x24;
/// `G_TEXRECTFLIP` (`texrectFlipLLE`, opcode `0x25`); public SGI *RDP
/// Command Summary* "Texture Rectangle Flip".
const TEXRECT_FLIP: u8 = 0x25;
/// `G_SETPRIMDEPTH` (`src/shared/rt64_f3d_defines.h:157`, pinned commit
/// `5473732a822a4423b5696e7cb18fecc425a59875`); public SGI *RDP Command
/// Summary* "Set Primitive Depth".
const SET_PRIM_DEPTH: u8 = 0xee & 0x3f;
/// `G_SETFOGCOLOR` (`src/shared/rt64_f3d_defines.h:148`); public SGI *RDP
/// Command Summary* "Set Fog Color".
const SET_FOG_COLOR: u8 = 0xf8 & 0x3f;
/// `G_SETBLENDCOLOR` (`src/shared/rt64_f3d_defines.h:147`); public SGI *RDP
/// Command Summary* "Set Blend Color".
const SET_BLEND_COLOR: u8 = 0xf9 & 0x3f;
/// `G_SETPRIMCOLOR` (`src/shared/rt64_f3d_defines.h:146`); public SGI *RDP
/// Command Summary* "Set Primitive Color".
const SET_PRIM_COLOR: u8 = 0xfa & 0x3f;
/// `G_SETENVCOLOR` (`src/shared/rt64_f3d_defines.h:145`); public SGI *RDP
/// Command Summary* "Set Environment Color".
const SET_ENV_COLOR: u8 = 0xfb & 0x3f;
/// `G_SETCOMBINE` (`src/shared/rt64_f3d_defines.h:144`); public SGI *RDP
/// Command Summary* "Set Combine Mode" / libultra `gDPSetCombineMode` /
/// `gsDPSetCombineLERP`.
const SET_COMBINE: u8 = 0xfc & 0x3f;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawDpcCommandLocation {
    workload: WorkloadIdentity,
    stream: RawStreamIdentity,
    stream_index: u32,
    chunk_index: u32,
    stream_byte_offset: u32,
    source_byte_offset: u32,
    wire_opcode: u8,
}

impl RawDpcCommandLocation {
    #[cfg(test)]
    pub const fn workload(self) -> WorkloadIdentity {
        self.workload
    }

    #[cfg(test)]
    pub const fn stream(self) -> RawStreamIdentity {
        self.stream
    }

    pub const fn stream_index(self) -> u32 {
        self.stream_index
    }

    pub const fn chunk_index(self) -> u32 {
        self.chunk_index
    }

    pub const fn stream_byte_offset(self) -> u32 {
        self.stream_byte_offset
    }

    pub const fn source_byte_offset(self) -> u32 {
        self.source_byte_offset
    }

    pub const fn wire_opcode(self) -> u8 {
        self.wire_opcode
    }
}

impl fmt::Display for RawDpcCommandLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "workload {} stream {} (index {}) chunk {} source byte offset {:#x} stream byte offset {:#x} wire opcode {:#04x}",
            self.workload,
            self.stream,
            self.stream_index,
            self.chunk_index,
            self.source_byte_offset,
            self.stream_byte_offset,
            self.wire_opcode,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FillRectangle {
    upper_left_x: u16,
    upper_left_y: u16,
    lower_right_x: u16,
    lower_right_y: u16,
}

impl FillRectangle {
    /// Reconstructs the decode payload from the four raw 12-bit wire
    /// fields. No longer test-only: `production`'s fill executor
    /// reconstructs one from the neutral `RdpFillRectangleCommand`, which
    /// carries the identical undivided wire fields precisely so the
    /// execution-time rectangle is the decoder's own, not a re-derivation.
    pub(crate) const fn from_wire_fields(
        upper_left_x: u16,
        upper_left_y: u16,
        lower_right_x: u16,
        lower_right_y: u16,
    ) -> Self {
        Self {
            upper_left_x,
            upper_left_y,
            lower_right_x,
            lower_right_y,
        }
    }

    pub const fn upper_left_x(self) -> u16 {
        self.upper_left_x
    }

    pub const fn upper_left_y(self) -> u16 {
        self.upper_left_y
    }

    pub const fn lower_right_x(self) -> u16 {
        self.lower_right_x
    }

    pub const fn lower_right_y(self) -> u16 {
        self.lower_right_y
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawDpcCommandKind {
    NoOp {
        variant: u8,
    },
    SetOtherMode(OtherMode),
    /// `G_SETSCISSOR` (`0x2d`), **staged RDP state**.
    ///
    /// Carries the rect exactly as
    /// [`crate::rt64_gbi_rdp_decode::decode_set_scissor`] -- the pinned
    /// RT64 port, reused verbatim rather than re-derived -- reads it, and
    /// stages into [`RdpState`]/[`RdpStateDelta`] like every other `Set*`
    /// kind here, as a [`crate::targets::RdpScissorRect`] in the same
    /// quarter-pixel units the wire carries.
    ///
    /// It was previously tracked-only, and this doc previously claimed
    /// "no draw, clip, or bounds computation in this crate reads a scissor
    /// rect today". That was accurate when written, and is precisely why a
    /// texrect overhanging the framebuffer was refused outright instead of
    /// clipped. `execute_texture_rectangle` now clips against this rect;
    /// pinned RT64 likewise intersects its current scissor with the draw
    /// rectangle (`src/hle/rt64_rdp.cpp:1214-1223`, commit `f0728a2`), so the
    /// value has to survive into durable state:
    /// a display list commonly sets the scissor once per frame and then
    /// submits several packets under it.
    SetScissor(crate::rt64_gbi_rdp_decode::SetScissorDecoded),
    SetColorImage(ColorImage),
    /// `G_SETZIMG` (`0xfe`) or its `G_SETMASKIMG` (`0x3e`) alias -- durably
    /// binds the RDRAM depth-buffer address across packets and task-batch runs.
    /// `stage_color_commands` seeds and persists per-pixel `(working_z, delta_z)`
    /// state keyed by this address in `ColorTargetRegistry`'s `RdramDepthBuffers`
    /// sidecar, keeping it coherent with `FillRectangle` and color writes that
    /// target or overlap the Z-image range. A `Z_CMP`/`Z_UPD` raw triangle
    /// without a bound `SetZImage` is refused by name (`DepthDrawWithoutZImage`).
    SetZImage(ZImage),
    SetFillColor(FillColor),
    SetEnvColor(Color4),
    SetPrimColor(PrimColor),
    SetBlendColor(Color4),
    SetFogColor(Color4),
    SetConvert(SetConvertState),
    SetKeyR(SetKeyRState),
    SetKeyGb(SetKeyGbState),
    SetPrimDepth(PrimDepth),
    SetCombine(CombineParams),
    FillRectangle(FillRectangle),
    SetTextureImage(crate::TextureImage),
    SetTile {
        tile: crate::TileIndex,
        descriptor: crate::TileDescriptor,
    },
    SetTileSize {
        tile: crate::TileIndex,
        size: crate::TileSize,
    },
    LoadSync(TmemLoadEpoch),
    LoadBlock(TmemLoad),
    LoadTile(TmemLoad),
    LoadTlut(TmemLoad),
    /// A LoadTile or LoadBlock that moves no texels on hardware (see
    /// `TmemLoadNoOpRule`). Admitted and discarded like `NoOp`.
    TmemLoadNoOp(crate::tmem::TmemLoadNoOp),
    FullSync(FullSyncOccurrence),
    RawTriangle(RawTriangle),
    TextureRectangle(RawTextureRectangle),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedRawDpcCommand {
    location: RawDpcCommandLocation,
    kind: RawDpcCommandKind,
}

impl DecodedRawDpcCommand {
    pub const fn location(self) -> RawDpcCommandLocation {
        self.location
    }

    pub(crate) const fn kind(self) -> RawDpcCommandKind {
        self.kind
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct RawDpcResourcePlan {
    tmem_source_identity: TmemLoadSourceIdentity,
    accesses: Box<[ResourceAccess]>,
    tmem_transfers: Box<[TmemTransferRecord]>,
    fill_spans: Box<[FillAccessSpan]>,
    /// One entry per non-empty color-target command (`FillRectangle`,
    /// `TextureRectangle`, `RawTriangle`), naming the declared guest read
    /// that carries its colour-image seed, or `None` when the target needs
    /// none. See [`FillSeedRead`].
    fill_seeds: Box<[FillSeedRead]>,
    /// Every `ColorTargetKey` written by a non-empty destination span in this
    /// decode, in touch order. Replaying it with overlap supersession (see
    /// [`PacketTargetLedger`]) yields the packet's surviving residents.
    written_targets: Box<[crate::targets::ColorTargetKey]>,
}

/// The color targets one packet's commands write, in stream order.
///
/// Mirrors `ColorTargetRegistry` residency: a write to one key supersedes
/// every overlapping key written earlier in the packet or known resident
/// before it, so the superseded key's next write declares a fresh guest seed
/// instead of trusting bytes that are stale over the overlap.
#[derive(Debug, Default)]
pub(crate) struct PacketTargetLedger {
    touched: Vec<crate::targets::ColorTargetKey>,
}

impl PacketTargetLedger {
    fn holds_current_bytes(&self, state: &RdpState, key: crate::targets::ColorTargetKey) -> bool {
        match self
            .touched
            .iter()
            .rev()
            .find(|touched| crate::targets::physical_ranges_overlap(touched.range(), key.range()))
        {
            Some(latest) => *latest == key,
            None => state.is_known_resident_target(&key),
        }
    }

    fn record(&mut self, key: crate::targets::ColorTargetKey) {
        if self.touched.last() != Some(&key) {
            self.touched.push(key);
        }
    }

    fn into_touch_order(self) -> Box<[crate::targets::ColorTargetKey]> {
        self.touched.into_boxed_slice()
    }
}

/// The exact ordered `ResourceAccess` run one admitted `FillRectangle`
/// pushed into the plan's own access list, recorded by `plan_fill` at the
/// moment it pushed them.
///
/// Exists so the production adapter can hand
/// `ExactRawDpcPlanWriter::push_fill_rectangle` the *decoder's* access slice
/// rather than re-deriving it: two independent derivations of the same
/// access list is exactly the divergence `ExactRawDpcPlanWriter::finish`'s
/// access-for-access check exists to catch, and re-deriving would turn that
/// sealed guarantee into a runtime coin flip.
///
/// `count` is `1` for a full-image-width fill and the rectangle's pixel
/// height otherwise -- a partial-width rectangle's rows occupy disjoint,
/// width-strided RDRAM ranges, so collapsing them would declare untouched
/// inter-row bytes as written. A zero count records a texrect whose clipped
/// footprint is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FillAccessSpan {
    command_index: u32,
    first_access_index: u32,
    count: u32,
}

impl FillAccessSpan {
    pub const fn first_access_index(self) -> u32 {
        self.first_access_index
    }

    pub const fn count(self) -> u32 {
        self.count
    }
}

#[derive(Debug, PartialEq, Eq)]
struct TmemTransferRecord {
    plan: TmemTransferPlan,
    words: Box<[TmemTransferWord]>,
}

#[derive(Debug)]
/// An immutable view whose load, ordered words, and exact journal slices have
/// been checked against one decoded resource plan. This is not a consuming
/// execution capability and may be reconstructed while that plan is borrowed.
pub struct BoundTmemTransfer<'a> {
    load: TmemLoad,
    source_accesses: &'a [ResourceAccess],
    destination_accesses: &'a [ResourceAccess],
    words: &'a [TmemTransferWord],
}

impl BoundTmemTransfer<'_> {
    pub const fn load(&self) -> TmemLoad {
        self.load
    }

    pub const fn source_accesses(&self) -> &[ResourceAccess] {
        self.source_accesses
    }

    pub const fn destination_accesses(&self) -> &[ResourceAccess] {
        self.destination_accesses
    }

    pub const fn words(&self) -> &[TmemTransferWord] {
        self.words
    }
}

/// A recorded `FillRectangle` access span could not be bound back to the
/// plan's own ordered access list. Every variant means the decoder and the
/// resource plan disagree about what an admitted fill writes -- a loud
/// rejection, never a silently substituted access slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FillAccessSpanError {
    #[error("no FillRectangle access span was declared for command #{command_index}")]
    FillNotDeclared { command_index: u32 },
    #[error("FillRectangle command #{command_index}'s access span is out of bounds")]
    AccessSliceOutOfBounds { command_index: u32 },
    #[error(
        "command #{command_index} recorded a zero-count access span where \
         non-empty render-target writes are required"
    )]
    UnexpectedZeroCountSpan { command_index: u32 },
    #[error(
        "FillRectangle command #{command_index}'s access span is not a run of \
         RenderTarget color-framebuffer writes"
    )]
    AccessDescriptorsDiffer { command_index: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TmemLoadSourcePlanError {
    #[error("TMEM source plan belongs to a different decode")]
    DecodeIdentityMismatch,
    #[error("TMEM source plan access slice is out of bounds")]
    AccessSliceOutOfBounds,
    #[error("TMEM source plan differs from the exact ordered source descriptors")]
    AccessDescriptorsDiffer,
    #[error("TMEM transfer plan is not declared by this decode")]
    TransferNotDeclared,
    #[error("TMEM destination plan belongs to a different source/decode identity")]
    DestinationDecodeIdentityMismatch,
    #[error("TMEM destination plan access slice is out of bounds")]
    DestinationAccessSliceOutOfBounds,
    #[error("TMEM destination plan differs from the canonical sorted destination union")]
    DestinationAccessDescriptorsDiffer,
}

impl RawDpcResourcePlan {
    pub fn accesses(&self) -> &[ResourceAccess] {
        &self.accesses
    }

    pub(crate) fn written_targets(&self) -> &[crate::targets::ColorTargetKey] {
        &self.written_targets
    }

    /// The exact ordered access slice `plan_fill` pushed for the admitted
    /// `FillRectangle` at decode-order position `command_index`, together
    /// with the span record itself.
    ///
    /// Every returned access is re-checked here to be an
    /// `AccessMode::Write`/`AccessPurpose::RenderTarget` RDRAM
    /// `ColorFramebuffer` region: the span was recorded by the decoder, but
    /// a span that no longer describes render-target writes means the plan
    /// and the decoder disagree, which is a loud rejection rather than a
    /// slice handed on unchecked.
    pub fn bind_fill_rectangle(
        &self,
        command_index: u32,
    ) -> Result<(FillAccessSpan, &[ResourceAccess]), FillAccessSpanError> {
        let span = self
            .fill_spans
            .iter()
            .copied()
            .find(|span| span.command_index == command_index)
            .ok_or(FillAccessSpanError::FillNotDeclared { command_index })?;
        let start = usize::try_from(span.first_access_index)
            .map_err(|_| FillAccessSpanError::AccessSliceOutOfBounds { command_index })?;
        let end = start
            .checked_add(span.count as usize)
            .ok_or(FillAccessSpanError::AccessSliceOutOfBounds { command_index })?;
        let accesses = self
            .accesses
            .get(start..end)
            .ok_or(FillAccessSpanError::AccessSliceOutOfBounds { command_index })?;
        if accesses.is_empty() {
            return Err(FillAccessSpanError::AccessSliceOutOfBounds { command_index });
        }
        let exact = accesses.iter().all(|access| {
            access.mode() == AccessMode::Write
                && access.purpose() == AccessPurpose::RenderTarget
                && matches!(
                    access.region(),
                    ResourceRegion::Rdram {
                        resource: RdramResource::ColorFramebuffer,
                        ..
                    }
                )
        });
        if !exact {
            return Err(FillAccessSpanError::AccessDescriptorsDiffer { command_index });
        }
        Ok((span, accesses))
    }

    /// The declared guest read carrying the colour-image seed for the draw
    /// at decode-order position `command_index`.
    ///
    /// `Ok(None)` means no guest-RDRAM seed read was needed -- either because
    /// the command is a full-extent `CycleType::Fill` overwrite, the target is
    /// already resident or seeded earlier in the packet/batch, or no host
    /// target height was configured for a decode-only draw.
    /// `Err(FillNotDeclared)` means no seed record exists for the command at
    /// all, which is a decoder bug rather than a seed-free draw, and is kept
    /// distinguishable for exactly that reason.
    pub fn bind_fill_seed(&self, command_index: u32) -> Result<Option<u32>, FillAccessSpanError> {
        self.fill_seeds
            .iter()
            .copied()
            .find(|seed| seed.command_index == command_index)
            .map(|seed| seed.access_index)
            .ok_or(FillAccessSpanError::FillNotDeclared { command_index })
    }

    /// The exact ordered access slice `plan_raw_triangle` pushed for the
    /// raw triangle at decode-order position `command_index`, or an empty slice
    /// when that triangle declared no destination write.
    ///
    /// Mirrors [`Self::bind_fill_rectangle`] -- same span table, same
    /// `Write`/`RenderTarget`/`ColorFramebuffer` re-check on every access --
    /// while remaining strict against recorded zero-count spans:
    /// `plan_raw_triangle` only records non-empty per-scanline spans and never
    /// emits a zero-count sentinel, whereas [`Self::bind_span_footprint`]
    /// distinguishes a proven empty texrect intersection (`PrimitiveClip::Empty`)
    /// from an unplanned footprint (`None`).
    pub fn bind_raw_triangle(
        &self,
        command_index: u32,
    ) -> Result<&[ResourceAccess], FillAccessSpanError> {
        match self.bind_span_footprint(command_index)? {
            Some(crate::PrimitiveClip::Visible(accesses)) => Ok(accesses),
            Some(crate::PrimitiveClip::Empty) => {
                Err(FillAccessSpanError::UnexpectedZeroCountSpan { command_index })
            }
            None => Ok(&[]),
        }
    }

    /// The exact ordered access footprint recorded in `fill_spans` for
    /// `command_index`.
    ///
    /// `None` means no footprint could be planned. `PrimitiveClip::Empty`
    /// records a proven zero-pixel draw so the texrect adapter can keep its
    /// zero-count span.
    fn bind_span_footprint(
        &self,
        command_index: u32,
    ) -> Result<Option<crate::PrimitiveClip<&[ResourceAccess]>>, FillAccessSpanError> {
        let Some(span) = self
            .fill_spans
            .iter()
            .copied()
            .find(|span| span.command_index == command_index)
        else {
            return Ok(None);
        };
        let start = usize::try_from(span.first_access_index)
            .map_err(|_| FillAccessSpanError::AccessSliceOutOfBounds { command_index })?;
        let end = start
            .checked_add(span.count as usize)
            .ok_or(FillAccessSpanError::AccessSliceOutOfBounds { command_index })?;
        let accesses = self
            .accesses
            .get(start..end)
            .ok_or(FillAccessSpanError::AccessSliceOutOfBounds { command_index })?;
        if accesses.is_empty() {
            return Ok(Some(crate::PrimitiveClip::Empty));
        }
        let exact = accesses.iter().all(|access| {
            access.mode() == AccessMode::Write
                && access.purpose() == AccessPurpose::RenderTarget
                && matches!(
                    access.region(),
                    ResourceRegion::Rdram {
                        resource: RdramResource::ColorFramebuffer,
                        ..
                    }
                )
        });
        if !exact {
            return Err(FillAccessSpanError::AccessDescriptorsDiffer { command_index });
        }
        Ok(Some(crate::PrimitiveClip::Visible(accesses)))
    }

    pub fn tmem_load_source_accesses(
        &self,
        plan: TmemLoadSourcePlan,
    ) -> Result<&[ResourceAccess], TmemLoadSourcePlanError> {
        if plan.identity() != self.tmem_source_identity {
            return Err(TmemLoadSourcePlanError::DecodeIdentityMismatch);
        }
        let start = usize::try_from(plan.first_access_index())
            .map_err(|_| TmemLoadSourcePlanError::AccessSliceOutOfBounds)?;
        let end = start
            .checked_add(usize::from(plan.access_count()))
            .ok_or(TmemLoadSourcePlanError::AccessSliceOutOfBounds)?;
        let accesses = self
            .accesses
            .get(start..end)
            .ok_or(TmemLoadSourcePlanError::AccessSliceOutOfBounds)?;
        let exact_descriptors = accesses.iter().enumerate().all(|(offset, access)| {
            access.operation().get() == plan.first_operation().get() + offset as u32
                && access.mode() == AccessMode::Read
                && match (access.purpose(), access.region()) {
                    (AccessPurpose::TmemLoadSource, ResourceRegion::Rdram {
                        resource: RdramResource::Buffer,
                        range,
                    }) => range.layout() == plan.identity().memory_layout(),
                    (AccessPurpose::TmemUnpopulatedSource, ResourceRegion::UnpopulatedRdram(range)) => {
                        ResourceRegion::tmem_source(
                            plan.identity().memory_layout(), range.start().get(), range.end(),
                        ).ok() == Some(access.region())
                    }
                    _ => false,
                }
        }) && accesses.iter().try_fold(0_u32, |total, access| {
            total.checked_add(access.region().declared_bytes())
        }) == Some(plan.total_bytes())
            && access_identity(accesses) == plan.source_access_identity();
        if !exact_descriptors {
            return Err(TmemLoadSourcePlanError::AccessDescriptorsDiffer);
        }
        Ok(accesses)
    }

    pub fn bind_tmem_transfer(
        &self,
        load: TmemLoad,
    ) -> Result<BoundTmemTransfer<'_>, TmemLoadSourcePlanError> {
        let TmemLoadContract::Transfer(plan) = load.contract();
        let record = self
            .tmem_transfers
            .iter()
            .find(|record| record.plan == plan)
            .ok_or(TmemLoadSourcePlanError::TransferNotDeclared)?;
        let source_accesses = self.tmem_load_source_accesses(plan.source())?;
        let destination = plan.destination();
        if destination.identity() != self.tmem_source_identity
            || destination.identity() != plan.source().identity()
            || destination.source_access_identity() != plan.source().source_access_identity()
        {
            return Err(TmemLoadSourcePlanError::DestinationDecodeIdentityMismatch);
        }
        let start = usize::try_from(destination.first_access_index())
            .map_err(|_| TmemLoadSourcePlanError::DestinationAccessSliceOutOfBounds)?;
        let end = start
            .checked_add(usize::from(destination.access_count()))
            .ok_or(TmemLoadSourcePlanError::DestinationAccessSliceOutOfBounds)?;
        let destination_accesses = self
            .accesses
            .get(start..end)
            .ok_or(TmemLoadSourcePlanError::DestinationAccessSliceOutOfBounds)?;
        let exact_descriptors = destination_accesses
            .iter()
            .enumerate()
            .all(|(offset, access)| {
                access.operation().get() == destination.first_operation().get() + offset as u32
                    && access.mode() == AccessMode::Write
                    && access.purpose() == AccessPurpose::TmemLoadDestination
                    && matches!(access.region(), ResourceRegion::Tmem(_))
            })
            && destination_accesses
                .iter()
                .try_fold(0_u32, |total, access| {
                    total.checked_add(access.region().declared_bytes())
                })
                == Some(destination.total_bytes())
            && access_identity(destination_accesses) == destination.destination_access_identity();
        if !exact_descriptors {
            return Err(TmemLoadSourcePlanError::DestinationAccessDescriptorsDiffer);
        }
        Ok(BoundTmemTransfer {
            load,
            source_accesses,
            destination_accesses,
            words: &record.words,
        })
    }
}

fn access_identity(accesses: &[ResourceAccess]) -> fn64_render_ir::JournalIdentity {
    let total_bytes = accesses
        .iter()
        .try_fold(0_u32, |total, access| {
            total.checked_add(access.region().declared_bytes())
        })
        .expect("decoder-admitted resource bytes fit u32");
    ResourceJournal::try_new(
        ResourceJournalLimits::try_new(accesses.len(), total_bytes)
            .expect("TMEM source slice is nonempty and bounded"),
        accesses.to_vec(),
    )
    .expect("TMEM source slice came from an admitted resource journal")
    .identity()
}

fn transfer_record(
    plan: TmemTransferPlan,
    accesses: &[ResourceAccess],
) -> Result<TmemTransferRecord, TmemLoadSourcePlanError> {
    let source_start = usize::try_from(plan.source().first_access_index())
        .map_err(|_| TmemLoadSourcePlanError::AccessSliceOutOfBounds)?;
    let source_end = source_start
        .checked_add(usize::from(plan.source().access_count()))
        .ok_or(TmemLoadSourcePlanError::AccessSliceOutOfBounds)?;
    let sources = accesses
        .get(source_start..source_end)
        .ok_or(TmemLoadSourcePlanError::AccessSliceOutOfBounds)?;
    let mut words = Vec::with_capacity(plan.transfer_words().get() as usize);
    for index in plan.transfer_words().indices() {
        let geometry = plan
            .geometry_for_word(index)
            .map_err(|_| TmemLoadSourcePlanError::AccessDescriptorsDiffer)?;
        let logical_offset = plan
            .logical_source_offset(index)
            .map_err(|_| TmemLoadSourcePlanError::AccessDescriptorsDiffer)?;
        // **Bound ROW-LOCALLY, not by walking concatenated lengths.**
        //
        // The declared source reads are PADDED to whole 64-bit words (each
        // row reads `words_per_row * 8` bytes, because hardware copies whole
        // words), so consecutive accesses are no longer contiguous in logical
        // texel space. Walking their lengths against a LOGICAL offset -- what
        // this did -- binds later rows into the wrong access as soon as a row
        // carries any padding.
        //
        // Each transfer word's row and position within it are already known
        // from the plan's own geometry, so the binding is direct: access
        // `first + row`, offset `within_row * 8`. A single-access plan
        // (LoadBlock, LoadTLUT) has `row == 0` and reduces to the previous
        // behaviour.
        let words_per_row = u32::from(plan.words_per_row().max(1));
        let row = index.get() / words_per_row;
        let within_row = index.get() % words_per_row;
        let source_ordinal = if sources.len() == 1 { 0 } else { row };
        let source_access_index = plan
            .source()
            .first_access_index()
            .checked_add(source_ordinal)
            .ok_or(TmemLoadSourcePlanError::AccessSliceOutOfBounds)?;
        let source_access_byte_offset = if sources.len() == 1 {
            logical_offset
        } else {
            within_row
                .checked_mul(8)
                .ok_or(TmemLoadSourcePlanError::AccessSliceOutOfBounds)?
        };
        if usize::try_from(source_ordinal).unwrap_or(usize::MAX) >= sources.len() {
            return Err(TmemLoadSourcePlanError::AccessSliceOutOfBounds);
        }
        words.push(TmemTransferWord::new(
            index,
            logical_offset,
            source_access_index,
            source_access_byte_offset,
            plan.defined_source_byte_mask(index)
                .map_err(|_| TmemLoadSourcePlanError::AccessDescriptorsDiffer)?,
            plan.defined_destination_byte_mask(index)
                .map_err(|_| TmemLoadSourcePlanError::AccessDescriptorsDiffer)?,
            geometry.destination_word(),
            geometry.row_advance(),
            geometry.odd_row_exchange(),
            geometry.physical(),
        ));
    }
    Ok(TmemTransferRecord {
        plan,
        words: words.into_boxed_slice(),
    })
}

#[cfg(test)]
#[derive(Debug)]
pub struct DecodedRawDpc {
    submitted: SubmittedTicket,
    base_state: RdpState,
    commands: Box<[DecodedRawDpcCommand]>,
    state_delta: RdpStateDelta,
    staged_state: StagedRdpState,
    resource_plan: RawDpcResourcePlan,
}

/// A decoder result whose resource plan is authoritative even though the
/// submitted ticket carried only a preflight seed journal. This type cannot
/// enter ordinary decoded execution; the planning adapter is its sole
/// consumer and seals the derived accesses into the real plan journal.
pub(crate) struct PlanningDecodedRawDpc {
    base_state: RdpState,
    commands: Box<[DecodedRawDpcCommand]>,
    state_delta: RdpStateDelta,
    resource_plan: RawDpcResourcePlan,
}

impl PlanningDecodedRawDpc {
    /// The rows `image` keys in this packet
    /// ([`crate::targets::ColorImageRows`]), or `None` when no host height is
    /// configured.
    pub(crate) fn color_target_rows(&self, image: ColorImage) -> Option<u32> {
        let configured = self.base_state.configured_color_target_height()?;
        Some(self.base_state.target_rows().rows(image, configured))
    }

    pub(crate) fn commands(&self) -> &[DecodedRawDpcCommand] {
        &self.commands
    }

    pub(crate) fn into_state_delta(self) -> RdpStateDelta {
        self.state_delta
    }

    pub(crate) const fn resource_plan(&self) -> &RawDpcResourcePlan {
        &self.resource_plan
    }
}

#[cfg(test)]
impl DecodedRawDpc {
    pub const fn submitted(&self) -> &SubmittedTicket {
        &self.submitted
    }

    pub fn commands(&self) -> &[DecodedRawDpcCommand] {
        &self.commands
    }

    pub const fn state_delta(&self) -> &RdpStateDelta {
        &self.state_delta
    }

    pub const fn staged_state(&self) -> &StagedRdpState {
        &self.staged_state
    }

    pub const fn resource_plan(&self) -> &RawDpcResourcePlan {
        &self.resource_plan
    }

    pub fn into_staged_state(self) -> StagedRdpState {
        self.staged_state
    }

    #[cfg(test)]
    pub(crate) fn into_submitted(self) -> SubmittedTicket {
        self.submitted
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum RawDpcDecodeError {
    #[error("workload {workload} is not admitted as raw DPC")]
    UnsupportedAdmission { workload: WorkloadIdentity },
    #[cfg(test)]
    #[error("workload {workload} cannot chain staged RDP state: {reason}")]
    StagedStateMismatch {
        workload: WorkloadIdentity,
        reason: &'static str,
    },
    #[error("{location}: command has no admitted public width")]
    UnknownCommandWidth { location: RawDpcCommandLocation },
    #[error("{location}: {width}-byte command is truncated with {available} bytes available")]
    TruncatedCommand {
        location: RawDpcCommandLocation,
        width: u32,
        available: u32,
    },
    #[error(
        "{location}: decoded opcode {decoded_opcode:#04x} has public width {width} but is outside the M3.2 subset"
    )]
    UnsupportedCommand {
        location: RawDpcCommandLocation,
        decoded_opcode: u8,
        width: u32,
    },
    #[error("{location}: state-invalid command: {reason}")]
    InvalidCommand {
        location: RawDpcCommandLocation,
        reason: &'static str,
    },
    #[error("workload {workload} resource-plan operation IDs overflow u32")]
    ResourcePlanOverflow { workload: WorkloadIdentity },
    #[cfg(test)]
    #[error(
        "workload {workload} resource journal differs from exact decoder plan: expected {} accesses, found {}",
        expected.len(),
        actual.len()
    )]
    JournalMismatch {
        workload: WorkloadIdentity,
        expected: Box<[ResourceAccess]>,
        actual: Box<[ResourceAccess]>,
    },
    #[error("{0}")]
    Ir(ValidationError),
}

impl From<ValidationError> for RawDpcDecodeError {
    fn from(error: ValidationError) -> Self {
        Self::Ir(error)
    }
}

#[cfg(test)]
pub fn decode_raw_dpc(
    submitted: SubmittedTicket,
    durable_state: &RdpState,
) -> Result<DecodedRawDpc, RawDpcDecodeError> {
    decode_exact_from_state(submitted, durable_state.fork_for_decode())
}

pub(crate) fn decode_raw_dpc_for_planning(
    submitted: SubmittedTicket,
    durable_state: &RdpState,
) -> Result<PlanningDecodedRawDpc, RawDpcDecodeError> {
    decode_derivation(submitted, durable_state.fork_for_decode())
        .map(RawDpcDecodeDerivation::into_planning)
}

#[cfg(test)]
pub fn decode_raw_dpc_after(
    submitted: SubmittedTicket,
    staged_state: StagedRdpState,
) -> Result<DecodedRawDpc, RawDpcDecodeError> {
    let workload = submitted.packet().identity();
    let (state, queue, prior_ordinal, prior_sequence) = staged_state.into_parts();
    if submitted.queue() != queue {
        return Err(RawDpcDecodeError::StagedStateMismatch {
            workload,
            reason: "submission queue differs from the staged-state owner",
        });
    }
    let WorkloadAdmission::RawDpc {
        transaction_sequence,
    } = submitted.packet().admission()
    else {
        return Err(RawDpcDecodeError::UnsupportedAdmission { workload });
    };
    if prior_ordinal.checked_add(1) != Some(submitted.ordinal()) {
        return Err(RawDpcDecodeError::StagedStateMismatch {
            workload,
            reason: "semantic submission is not the immediate successor",
        });
    }
    if prior_sequence.checked_add(1) != Some(transaction_sequence) {
        return Err(RawDpcDecodeError::StagedStateMismatch {
            workload,
            reason: "raw-DPC transaction sequence is not the immediate successor",
        });
    }
    decode_exact_from_state(submitted, state)
}

struct RawDpcDecodeDerivation {
    #[cfg(test)]
    submitted: SubmittedTicket,
    base_state: RdpState,
    commands: Box<[DecodedRawDpcCommand]>,
    state_delta: RdpStateDelta,
    #[cfg(test)]
    staged_state: StagedRdpState,
    resource_plan: RawDpcResourcePlan,
}

impl RawDpcDecodeDerivation {
    #[cfg(test)]
    fn into_exact(self) -> DecodedRawDpc {
        DecodedRawDpc {
            submitted: self.submitted,
            base_state: self.base_state,
            commands: self.commands,
            state_delta: self.state_delta,
            staged_state: self.staged_state,
            resource_plan: self.resource_plan,
        }
    }

    fn into_planning(self) -> PlanningDecodedRawDpc {
        PlanningDecodedRawDpc {
            base_state: self.base_state,
            commands: self.commands,
            state_delta: self.state_delta,
            resource_plan: self.resource_plan,
        }
    }
}

#[cfg(test)]
fn decode_exact_from_state(
    submitted: SubmittedTicket,
    state: RdpState,
) -> Result<DecodedRawDpc, RawDpcDecodeError> {
    let derived = decode_derivation(submitted, state)?;
    let actual = derived.submitted.packet().journal().accesses();
    let expected = derived.resource_plan.accesses();
    if actual != expected {
        return Err(RawDpcDecodeError::JournalMismatch {
            workload: derived.submitted.packet().identity(),
            expected: expected.to_vec().into_boxed_slice(),
            actual: actual.to_vec().into_boxed_slice(),
        });
    }
    Ok(derived.into_exact())
}

fn decode_derivation(
    submitted: SubmittedTicket,
    mut state: RdpState,
) -> Result<RawDpcDecodeDerivation, RawDpcDecodeError> {
    let packet = submitted.packet();
    let workload = packet.identity();
    let flattened: Vec<FlattenedStream> = packet
        .streams()
        .iter()
        .enumerate()
        .map(|(stream_index, stream)| FlattenedStream::new(workload, stream_index, stream))
        .collect();
    // Raised before the fork: every key this packet binds reads its rows from
    // here, and the executor reads the same rows from the carry-in.
    let raised_rows = raised_target_rows(&state, &flattened, packet.memory_layout());
    if let Some(rows) = raised_rows {
        state.set_target_rows(rows);
    }
    // The plan writer needs inherited draw state before this stream's
    // first SetOtherMode, SetColorImage, or SetFillColor.
    let base_state = state.fork_for_decode();
    let submission = submitted.identity();
    let WorkloadAdmission::RawDpc {
        #[cfg(test)]
        transaction_sequence,
        ..
    } = packet.admission()
    else {
        return Err(RawDpcDecodeError::UnsupportedAdmission { workload });
    };
    #[cfg(test)]
    let queue = submitted.queue();
    #[cfg(test)]
    let submission_ordinal = submitted.ordinal();
    let tmem_source_identity = TmemLoadSourceIdentity::new(
        workload,
        packet.journal().identity(),
        submission,
        packet.memory_layout(),
    );

    let mut planned = Vec::new();
    for stream in packet.streams() {
        for range in stream.contiguous_source_ranges() {
            let region = match stream {
                RawCommandStream::Dram(_) => ResourceRegion::Rdram {
                    resource: RdramResource::RawCommands,
                    range: packet.memory_layout().range(range.start(), range.end())?,
                },
                RawCommandStream::Xbus(_) => {
                    ResourceRegion::RspDmem(DmemRange::try_new(range.start(), range.end())?)
                }
            };
            push_access(
                workload,
                &mut planned,
                AccessMode::Read,
                AccessPurpose::CommandDecode,
                region,
            )?;
        }
    }

    let mut delta = RdpStateDelta::default();
    if let Some(rows) = raised_rows {
        delta.set_target_rows(rows);
    }
    let mut commands = Vec::new();
    let mut fill_spans: Vec<FillAccessSpan> = Vec::new();
    let mut fill_seeds: Vec<FillSeedRead> = Vec::new();
    let mut seeded_targets = PacketTargetLedger::default();
    for flattened in &flattened {
        decode_stream(
            flattened,
            packet.memory_layout(),
            &mut state,
            tmem_source_identity,
            &mut delta,
            &mut planned,
            &mut commands,
            &mut fill_spans,
            &mut fill_seeds,
            &mut seeded_targets,
        )?;
    }

    let resource_accesses = planned.into_boxed_slice();
    let tmem_transfers = commands
        .iter()
        .filter_map(|command| match command.kind {
            RawDpcCommandKind::LoadBlock(load)
            | RawDpcCommandKind::LoadTile(load)
            | RawDpcCommandKind::LoadTlut(load) => Some(load.transfer_plan()),
            _ => None,
        })
        .map(|plan| {
            transfer_record(plan, &resource_accesses)
                .expect("decoder-created TMEM transfer must bind its exact admitted journal")
        })
        .collect::<Vec<_>>()
        .into_boxed_slice();
    #[cfg(test)]
    let staged_state =
        StagedRdpState::from_transaction(state, queue, submission_ordinal, transaction_sequence);

    let commands = commands.into_boxed_slice();
    let resource_plan = RawDpcResourcePlan {
        tmem_source_identity,
        accesses: resource_accesses,
        tmem_transfers,
        fill_spans: fill_spans.into_boxed_slice(),
        fill_seeds: fill_seeds.into_boxed_slice(),
        written_targets: seeded_targets.into_touch_order(),
    };
    Ok(RawDpcDecodeDerivation {
        #[cfg(test)]
        submitted,
        base_state,
        commands,
        state_delta: delta,
        #[cfg(test)]
        staged_state,
        resource_plan,
    })
}

#[derive(Clone, Copy)]
struct ChunkSpan {
    index: u32,
    stream_start: u32,
    stream_end: u32,
    source_start: u32,
}

struct FlattenedStream {
    workload: WorkloadIdentity,
    stream: RawStreamIdentity,
    stream_index: u32,
    bytes: Vec<u8>,
    chunks: Vec<ChunkSpan>,
    full_syncs: Vec<FullSyncOccurrence>,
}

/// One decoded `SetScissor` as the rect the decoder latches.
fn scissor_rect(
    decoded: crate::rt64_gbi_rdp_decode::SetScissorDecoded,
) -> crate::targets::RdpScissorRect {
    // `p0`/`p1` mask to twelve bits and never sign-extend, so every
    // coordinate is in `0..=4095` and fits a `u16`. The `expect`s are loud
    // traps on that invariant rather than silent `as` truncations, matching
    // `neutral_scissor`'s own treatment of the identical decode.
    let quarter = |value: i32, field: &str| {
        u16::try_from(value)
            .unwrap_or_else(|_| panic!("SetScissor {field} is a 12-bit field: {value}"))
    };
    crate::targets::RdpScissorRect::from_wire_quarter_pixels(
        decoded.mode,
        quarter(decoded.ulx, "ulx"),
        quarter(decoded.uly, "uly"),
        quarter(decoded.lrx, "lrx"),
        quarter(decoded.lry, "lry"),
    )
}

/// The colour-image rows after this packet: every draw that writes rows past
/// the configured height raises its image's rows
/// ([`crate::targets::ColorImageRows`]), or `None` when no draw does.
///
/// A pre-scan, because a key's rows must be known before the packet's first
/// draw is planned, and the draw that raises them can come later in the same
/// packet. A draw raises its image to the rows it can write: its own lower
/// edge, clipped by the scissor in effect and by the image's last row in
/// installed RDRAM. The scissor alone is not enough: games commonly set one
/// far taller than their framebuffer and never draw below it.
fn raised_target_rows(
    state: &RdpState,
    streams: &[FlattenedStream],
    layout: fn64_render_ir::PhysicalMemoryLayout,
) -> Option<crate::targets::ColorImageRows> {
    let configured = state.configured_color_target_height()?;
    if configured == 0 {
        return None;
    }
    // `(address, width, rows that fit in installed RDRAM)`; `None` rows for
    // an image no colour target can key (4-bit).
    let bound = |address: u32, width: u32, size: PixelSize| {
        let bytes_per_pixel = match size {
            PixelSize::Bits16 => 2,
            PixelSize::Bits32 => 4,
            PixelSize::Bits8 => 1,
            PixelSize::Bits4 => return (address, width, None),
        };
        let resident = layout
            .bytes()
            .checked_sub(address)
            .map(|bytes| bytes / (width * bytes_per_pixel));
        (address, width, resident)
    };
    let mut image = state
        .color_image()
        .map(|image| bound(image.address().get(), image.width(), image.size()));
    let mut scissor = state.scissor();
    let mut cycle_type = state.other_mode().cycle_type();
    let mut rows = *state.target_rows();
    let mut raised = false;
    for (opcode, w0, w1) in streams.iter().flat_map(FlattenedStream::command_words) {
        // The draw's lower edge as a row count, in quarter-pixel wire units.
        // Copy and fill cycles write their lower-right row; one- and
        // two-cycle rectangles and every triangle stop short of their edge.
        let lower_edge = match opcode {
            SET_COLOR_IMAGE => {
                let size = match (w0 >> 19) & 0x3 {
                    0 => PixelSize::Bits4,
                    1 => PixelSize::Bits8,
                    2 => PixelSize::Bits16,
                    _ => PixelSize::Bits32,
                };
                image = Some(bound(w1 & 0x00ff_ffff, (w0 & 0x0fff) + 1, size));
                continue;
            }
            SET_SCISSOR => {
                scissor = Some(scissor_rect(
                    crate::rt64_gbi_rdp_decode::decode_set_scissor(w0, w1),
                ));
                continue;
            }
            SET_OTHER_MODE => {
                cycle_type = OtherMode::from_wire(w0 & 0x00ff_ffff, w1).cycle_type();
                continue;
            }
            TEXRECT | TEXRECT_FLIP | FILL_RECTANGLE => {
                let lower = w0 & 0x0fff;
                match cycle_type {
                    CycleType::Copy | CycleType::Fill => (lower >> 2) + 1,
                    CycleType::OneCycle | CycleType::TwoCycle => lower.div_ceil(4),
                }
            }
            // YL, a signed 11.2 field in the low 14 bits of word 0.
            0x08..=0x0f => {
                let yl = ((w0 & 0x3fff) << 18) as i32 >> 18;
                u32::try_from(yl).map_or(0, |yl| yl.div_ceil(4))
            }
            _ => continue,
        };
        if let (Some((address, width, Some(resident))), Some(scissor)) = (image, scissor) {
            let limit = lower_edge.min(scissor.row_limit()).min(resident);
            if limit > configured {
                rows.raise(address, width, limit);
                raised = true;
            }
        }
    }
    raised.then_some(rows)
}

impl FlattenedStream {
    /// Every command's opcode and first two words, in order. Stops at the
    /// first command it cannot size or that runs past the stream's end; the
    /// decoder refuses that command by name.
    fn command_words(&self) -> impl Iterator<Item = (u8, u32, u32)> + '_ {
        let mut offset = 0usize;
        core::iter::from_fn(move || {
            let wire_opcode = *self.bytes.get(offset)?;
            let width = raw_rdp_command_width(wire_opcode)? as usize;
            let command = self.bytes.get(offset..offset + width)?;
            offset += width;
            let w0 = u32::from_be_bytes(command[..4].try_into().expect("width is at least 8"));
            let w1 = u32::from_be_bytes(command[4..8].try_into().expect("width is at least 8"));
            Some((wire_opcode & 0x3f, w0, w1))
        })
    }

    fn new(workload: WorkloadIdentity, stream_index: usize, stream: &RawCommandStream) -> Self {
        let mut bytes = Vec::with_capacity(stream.byte_len() as usize);
        let mut chunks = Vec::with_capacity(stream.chunk_count());
        let mut stream_start = 0;
        match stream {
            RawCommandStream::Dram(stream) => {
                for (index, chunk) in stream.chunks().iter().enumerate() {
                    bytes.extend(chunk.words().iter().flat_map(|word| word.to_be_bytes()));
                    let stream_end = stream_start + chunk.range().len();
                    chunks.push(ChunkSpan {
                        index: index as u32,
                        stream_start,
                        stream_end,
                        source_start: chunk.range().start().get(),
                    });
                    stream_start = stream_end;
                }
            }
            RawCommandStream::Xbus(stream) => {
                for (index, chunk) in stream.chunks().iter().enumerate() {
                    bytes.extend_from_slice(chunk.bytes());
                    let stream_end = stream_start + chunk.range().len();
                    chunks.push(ChunkSpan {
                        index: index as u32,
                        stream_start,
                        stream_end,
                        source_start: chunk.range().start(),
                    });
                    stream_start = stream_end;
                }
            }
        }
        Self {
            workload,
            stream: stream.identity(),
            stream_index: stream_index as u32,
            bytes,
            chunks,
            full_syncs: stream.full_sync_occurrences().to_vec(),
        }
    }

    fn location(&self, stream_byte_offset: u32, wire_opcode: u8) -> RawDpcCommandLocation {
        let chunk = self
            .chunks
            .iter()
            .find(|chunk| stream_byte_offset < chunk.stream_end)
            .or_else(|| self.chunks.last())
            .expect("IR command streams are nonempty");
        let within = stream_byte_offset.saturating_sub(chunk.stream_start);
        RawDpcCommandLocation {
            workload: self.workload,
            stream: self.stream,
            stream_index: self.stream_index,
            chunk_index: chunk.index,
            stream_byte_offset,
            source_byte_offset: chunk.source_start + within,
            wire_opcode,
        }
    }
}

/// Unmodeled-path census: the full RDP configuration of one decoded draw,
/// keyed as `[opcode << 32 | other_mode_high, other_mode_low, combine_low,
/// combine_high]` and tagged by whether this draw's plan was admitted. A
/// stream decoded for planning and again exactly counts twice; the census
/// ranks by ROM, not by count.
fn census_draw(opcode: u8, state: &RdpState, admitted: bool) {
    if fn64_diag::armed() {
        let (other_mode, combine) = (state.other_mode(), state.combine());
        fn64_diag::render_mode(
            "rdp.draw",
            &[
                (u64::from(opcode) << 32) | u64::from(other_mode.high()),
                u64::from(other_mode.low()),
                u64::from(combine.low()),
                u64::from(combine.high()),
            ],
            admitted,
        );
    }
}

fn decode_stream(
    stream: &FlattenedStream,
    layout: fn64_render_ir::PhysicalMemoryLayout,
    state: &mut RdpState,
    tmem_source_identity: TmemLoadSourceIdentity,
    delta: &mut RdpStateDelta,
    planned: &mut Vec<ResourceAccess>,
    commands: &mut Vec<DecodedRawDpcCommand>,
    fill_spans: &mut Vec<FillAccessSpan>,
    fill_seeds: &mut Vec<FillSeedRead>,
    seeded_targets: &mut PacketTargetLedger,
) -> Result<(), RawDpcDecodeError> {
    let mut offset = 0usize;
    while offset < stream.bytes.len() {
        let wire_opcode = stream.bytes[offset];
        let location = stream.location(offset as u32, wire_opcode);
        let Some(width) = raw_rdp_command_width(wire_opcode) else {
            return Err(RawDpcDecodeError::UnknownCommandWidth { location });
        };
        let available = stream.bytes.len() - offset;
        if available < width as usize {
            return Err(RawDpcDecodeError::TruncatedCommand {
                location,
                width,
                available: available as u32,
            });
        }
        let command = &stream.bytes[offset..offset + width as usize];
        let w0 = u32::from_be_bytes(command[..4].try_into().expect("width is at least 8"));
        let w1 = u32::from_be_bytes(command[4..8].try_into().expect("width is at least 8"));
        let opcode = wire_opcode & 0x3f;
        let kind = match opcode {
            0x00..=0x07 => RawDpcCommandKind::NoOp { variant: opcode },
            // The three ids WM2000 issues that this decoder used to abort on.
            // All three are admitted as `NoOp`, which is admitted and
            // discarded (`production_adapter`'s `NoOp` arm) and stages no
            // `RdpState`/`RdpStateDelta` -- so admitting them cannot move a
            // pixel, exactly the property that makes this safe to do without
            // designing a semantic.
            //
            // Measured, not assumed: 20,800 `SyncPipe` + 1,808 `SyncTile` +
            // 219 terminators, across 218/218 frames
            // (`docs/rt64/RT64-WM2000-CENSUS.md` §3). Each rejection aborted the
            // WHOLE stream rather than one command, so these three ids alone
            // held 0% of frames at zero decoded.
            //
            // `SyncPipe`/`SyncTile` are real RDP commands whose effect is
            // pipeline sequencing, not rasterization; `ReferenceBackend`
            // already groups them with `SyncLoad` as a no-op arm
            // (`fn64-render-reference`'s `gbi/stream.rs`), and this follows
            // that precedent rather than inventing a second reading.
            //
            // Nonclaim, and the reason these are `NoOp` rather than named
            // kinds: discarding a sync is correct only because this backend
            // has no pipeline to sequence. It is not a claim that RDP
            // synchronization is semantically empty. A backend that later
            // models pipeline hazards must revisit this arm, not inherit it.
            SYNC_PIPE | SYNC_TILE | STREAM_TERMINATOR => {
                RawDpcCommandKind::NoOp { variant: opcode }
            }
            SET_OTHER_MODE => {
                let value = OtherMode::from_wire(w0 & 0x00ff_ffff, w1);
                delta.set_other_mode(value);
                state.apply(delta);
                RawDpcCommandKind::SetOtherMode(value)
            }
            SET_COLOR_IMAGE => {
                let format = match (w0 >> 21) & 0x7 {
                    0 => ImageFormat::Rgba,
                    1 => ImageFormat::Yuv,
                    2 => ImageFormat::ColorIndex,
                    3 => ImageFormat::IntensityAlpha,
                    4 => ImageFormat::Intensity,
                    _ => {
                        return Err(RawDpcDecodeError::InvalidCommand {
                            location,
                            reason: "SetColorImage format is reserved",
                        });
                    }
                };
                let size = match (w0 >> 19) & 0x3 {
                    0 => PixelSize::Bits4,
                    1 => PixelSize::Bits8,
                    2 => PixelSize::Bits16,
                    _ => PixelSize::Bits32,
                };
                // paraLLEl-RDP (`op_set_color_image`) and RT64
                // (`RDP::setColorImage`) take any 24-bit address; retail games
                // bind 8- and 16-byte aligned framebuffers (#373). Below 8
                // bytes is a lane gap shared with `fn64-render-reference`
                // (`validate_reference_color_image`), whose RGBA16 hidden-bit pairs
                // and RGBA32 writes are word-addressed from the base.
                let address = w1 & 0x00ff_ffff;
                if !address.is_multiple_of(8) {
                    return Err(RawDpcDecodeError::InvalidCommand {
                        location,
                        reason: "SetColorImage address is not 8-byte aligned (lane gap shared with fn64-render-reference)",
                    });
                }
                let address =
                    layout
                        .address(address)
                        .map_err(|_| RawDpcDecodeError::InvalidCommand {
                            location,
                            reason: "SetColorImage address is outside installed RDRAM",
                        })?;
                let value = ColorImage::from_wire(format, size, (w0 & 0x0fff) + 1, address);
                delta.set_color_image(value);
                state.apply(delta);
                RawDpcCommandKind::SetColorImage(value)
            }
            SET_Z_IMAGE => {
                // Both `G_SETZIMG` (`0xfe`) and `G_SETMASKIMG` (`0x3e`)
                // funnel here (both mask to `0x3e`). The physical RDRAM
                // address is masked to 24 bits, range-checked against
                // installed RDRAM (matching `SetColorImage`), and applied
                // durably to `RdpState` so subsequent packets and task-batch
                // runs inherit the bound depth surface.
                let address = w1 & 0x00ff_ffff;
                let address =
                    layout
                        .address(address)
                        .map_err(|_| RawDpcDecodeError::InvalidCommand {
                            location,
                            reason: "SetZImage address is outside installed RDRAM",
                        })?;
                let value = ZImage::from_wire(address);
                delta.set_z_image(value);
                state.apply(delta);
                RawDpcCommandKind::SetZImage(value)
            }
            SET_FILL_COLOR => {
                let value = FillColor::from_wire(w1);
                delta.set_fill_color(value);
                state.apply(delta);
                RawDpcCommandKind::SetFillColor(value)
            }
            SET_ENV_COLOR => {
                let value = Color4::from_wire(w1);
                delta.set_env_color(value);
                state.apply(delta);
                RawDpcCommandKind::SetEnvColor(value)
            }
            SET_PRIM_COLOR => {
                let value = PrimColor::from_wire(w0, w1);
                delta.set_prim_color(value);
                state.apply(delta);
                RawDpcCommandKind::SetPrimColor(value)
            }
            SET_BLEND_COLOR => {
                let value = Color4::from_wire(w1);
                delta.set_blend_color(value);
                state.apply(delta);
                RawDpcCommandKind::SetBlendColor(value)
            }
            SET_FOG_COLOR => {
                let value = Color4::from_wire(w1);
                delta.set_fog_color(value);
                state.apply(delta);
                RawDpcCommandKind::SetFogColor(value)
            }
            SET_CONVERT => {
                let value = SetConvertState::from_wire(w0, w1);
                delta.set_convert(value);
                state.apply(delta);
                RawDpcCommandKind::SetConvert(value)
            }
            SET_KEY_R => {
                let value = SetKeyRState::from_wire(w1);
                delta.set_key_r(value);
                state.apply(delta);
                RawDpcCommandKind::SetKeyR(value)
            }
            SET_KEY_GB => {
                let value = SetKeyGbState::from_wire(w0, w1);
                delta.set_key_gb(value);
                state.apply(delta);
                RawDpcCommandKind::SetKeyGb(value)
            }
            SET_SCISSOR => {
                // Reuses the pinned RT64 port verbatim. `ulx`/`uly` come
                // from `p0(w0, 12, 12)`/`p0(w0, 0, 12)` -- both inside w0's
                // low 24-bit payload -- so passing the full wire word here
                // (opcode byte still in bits 24:31) reads exactly the same
                // fields the RT64 decoder would; no masking is needed and
                // none is applied, matching how `SET_COMBINE` below passes
                // `w0` unmasked.
                //
                // **Staged now, not merely tracked.** It used to be
                // tracked-only, on the reasoning that nothing in this crate
                // read a scissor rect -- true when written, and no longer
                // true: `execute_texture_rectangle` clips against it (see
                // `targets::clip_texrect_extent`); pinned RT64 also
                // intersects its scissor and draw rectangles
                // (`src/hle/rt64_rdp.cpp:1214-1223`, commit `f0728a2`), so
                // keeping it out of `RdpState`
                // would silently unscissor every packet that inherits the
                // rect from an earlier one.
                //
                // Latched in the decoder's own quarter-pixel wire units.
                // Public libultra `include/ultra64/gbi.h:4794-4837` encodes
                // the four coordinates as twelve-bit fields scaled by four,
                // or accepts the fractional wire values directly.
                let decoded = crate::rt64_gbi_rdp_decode::decode_set_scissor(w0, w1);
                delta.set_scissor(scissor_rect(decoded));
                state.apply(delta);
                RawDpcCommandKind::SetScissor(decoded)
            }
            SET_PRIM_DEPTH => {
                let value = PrimDepth::from_wire(w1);
                delta.set_prim_depth(value);
                state.apply(delta);
                RawDpcCommandKind::SetPrimDepth(value)
            }
            SET_COMBINE => {
                // `RDP::setCombine` stores `combineL = combine & 0xFFFFFFFF`
                // (exactly `w0`, unmasked -- RT64 never strips its top
                // opcode byte) and `combineH = combine >> 32` (exactly
                // `w1`). `w0` here is the full 32-bit wire word this
                // decoder already extracted above, before the `& 0x3f`
                // opcode mask below it was ever applied to `opcode`.
                let value = CombineParams::from_wire(w0, w1);
                delta.set_combine(value);
                state.apply(delta);
                RawDpcCommandKind::SetCombine(value)
            }
            FILL_RECTANGLE => {
                let rectangle = FillRectangle {
                    upper_left_x: ((w1 >> 12) & 0x0fff) as u16,
                    upper_left_y: (w1 & 0x0fff) as u16,
                    lower_right_x: ((w0 >> 12) & 0x0fff) as u16,
                    lower_right_y: (w0 & 0x0fff) as u16,
                };
                // `commands.len()` is this command's own decode-order
                // index: `commands` accumulates across every stream in the
                // packet and this command is pushed at the bottom of this
                // same loop iteration, so the value read here is exactly
                // the index it will occupy. The span is recorded by
                // `plan_fill` itself, at the moment it pushes the accesses,
                // so the recorded run can never drift from the pushed one.
                let command_index = u32::try_from(commands.len()).map_err(|_| {
                    RawDpcDecodeError::ResourcePlanOverflow {
                        workload: location.workload,
                    }
                })?;
                let plan = plan_fill(
                    location,
                    command_index,
                    rectangle,
                    layout,
                    state,
                    planned,
                    fill_spans,
                    fill_seeds,
                    seeded_targets,
                );
                census_draw(FILL_RECTANGLE, state, plan.is_ok());
                plan?;
                RawDpcCommandKind::FillRectangle(rectangle)
            }
            LOAD_SYNC | LOAD_TLUT | SET_TILE_SIZE | LOAD_BLOCK | LOAD_TILE | SET_TILE
            | SET_TEXTURE_IMAGE => {
                let first_access_index = u32::try_from(planned.len()).map_err(|_| {
                    RawDpcDecodeError::ResourcePlanOverflow {
                        workload: location.workload,
                    }
                })?;
                let first_operation = match planned.last() {
                    Some(access) => access.operation().get().checked_add(1).ok_or(
                        RawDpcDecodeError::ResourcePlanOverflow {
                            workload: location.workload,
                        },
                    )?,
                    None => 0,
                };
                let (command, accesses) = decode_tmem_command(
                    opcode,
                    w0,
                    w1,
                    layout,
                    state.tmem_mut(),
                    TmemSourcePlanStart::new(
                        tmem_source_identity,
                        first_access_index,
                        OperationId::new(first_operation),
                    ),
                )
                .map_err(|error| RawDpcDecodeError::InvalidCommand {
                    location,
                    reason: error.reason(),
                })?;
                if planned
                    .len()
                    .checked_add(accesses.len())
                    .is_none_or(|count| count > MAX_RESOURCE_ACCESSES)
                {
                    return Err(RawDpcDecodeError::InvalidCommand {
                        location,
                        reason: "TMEM load exceeds the bounded resource-plan access count",
                    });
                }
                planned.extend(accesses);
                delta.set_tmem(state.tmem().clone());
                match command {
                    TmemCommand::SetTextureImage(image) => {
                        RawDpcCommandKind::SetTextureImage(image)
                    }
                    TmemCommand::SetTile { tile, descriptor } => {
                        RawDpcCommandKind::SetTile { tile, descriptor }
                    }
                    TmemCommand::SetTileSize { tile, size } => {
                        RawDpcCommandKind::SetTileSize { tile, size }
                    }
                    TmemCommand::LoadSync(epoch) => RawDpcCommandKind::LoadSync(epoch),
                    TmemCommand::LoadBlock(load) => RawDpcCommandKind::LoadBlock(load),
                    TmemCommand::LoadTile(load) => RawDpcCommandKind::LoadTile(load),
                    TmemCommand::LoadTlut(load) => RawDpcCommandKind::LoadTlut(load),
                    TmemCommand::LoadNoOp(no_op) => RawDpcCommandKind::TmemLoadNoOp(no_op),
                }
            }
            FULL_SYNC => {
                let Some(sync) = stream
                    .full_syncs
                    .iter()
                    .find(|sync| sync.stream_byte_offset == offset as u32)
                    .copied()
                else {
                    return Err(RawDpcDecodeError::InvalidCommand {
                        location,
                        reason: "FullSync lacks the matching capture observation",
                    });
                };
                if sync.chunk_index != location.chunk_index
                    || sync.source_address != location.source_byte_offset
                {
                    return Err(RawDpcDecodeError::InvalidCommand {
                        location,
                        reason: "FullSync capture observation has different chunk/source identity",
                    });
                }
                RawDpcCommandKind::FullSync(sync)
            }
            0x08..=0x0f => {
                // `command` is already sliced to exactly `width` bytes above,
                // and `width` came from `raw_rdp_command_width(opcode)`,
                // which the module-level test
                // `word_counts_match_raw_rdp_command_width_table` proves
                // equals `triangle::triangle_word_count` for every triangle
                // opcode -- so this length can never actually mismatch here.
                let triangle = triangle::RawTriangle::decode(opcode, command)
                    .expect("command slice length was already proven exact above");
                // Same span-recording contract as `FILL_RECTANGLE` and
                // `TEXTURE_RECTANGLE` above: `commands.len()` is this
                // command's own decode-order index, and the access run is
                // recorded by `plan_raw_triangle` at the moment it pushes,
                // so the span can never drift from the pushed accesses.
                let command_index = u32::try_from(commands.len()).map_err(|_| {
                    RawDpcDecodeError::ResourcePlanOverflow {
                        workload: location.workload,
                    }
                })?;
                let plan = plan_raw_triangle(
                    location,
                    command_index,
                    &triangle,
                    layout,
                    state,
                    planned,
                    fill_spans,
                    fill_seeds,
                    seeded_targets,
                );
                census_draw(opcode, state, plan.is_ok());
                plan?;
                RawDpcCommandKind::RawTriangle(triangle)
            }
            TEXRECT | TEXRECT_FLIP => {
                // `command` is already sliced to exactly `width` bytes above,
                // and `width` came from `raw_rdp_command_width(opcode)`,
                // which returns 16 for both `TEXRECT`/`TEXRECT_FLIP`
                // (`fn64-render/src/rdp_completion.rs`'s
                // `RDP_TEXRECT | RDP_TEXRECTFLIP => 16` arm) -- exactly
                // `TEXTURE_RECTANGLE_COMMAND_BYTES`, so this length can
                // never actually mismatch here.
                let rectangle = texture_rectangle::RawTextureRectangle::decode(opcode, command)
                    .expect("command slice length was already proven exact above");
                // Same span-recording contract as `FILL_RECTANGLE` above:
                // `commands.len()` is this command's own decode-order index,
                // and the access run is recorded by `plan_render_target_rows`
                // at the moment it pushes, so the span can never drift from
                // the pushed accesses.
                let command_index = u32::try_from(commands.len()).map_err(|_| {
                    RawDpcDecodeError::ResourcePlanOverflow {
                        workload: location.workload,
                    }
                })?;
                let plan = plan_texture_rectangle(
                    location,
                    command_index,
                    rectangle,
                    layout,
                    state,
                    planned,
                    fill_spans,
                    fill_seeds,
                    seeded_targets,
                );
                census_draw(opcode, state, plan.is_ok());
                plan?;
                RawDpcCommandKind::TextureRectangle(rectangle)
            }
            _ => {
                return Err(RawDpcDecodeError::UnsupportedCommand {
                    location,
                    decoded_opcode: opcode,
                    width,
                });
            }
        };
        commands.push(DecodedRawDpcCommand { location, kind });
        offset += width as usize;
    }
    Ok(())
}

fn plan_fill(
    location: RawDpcCommandLocation,
    command_index: u32,
    rectangle: FillRectangle,
    layout: fn64_render_ir::PhysicalMemoryLayout,
    state: &RdpState,
    planned: &mut Vec<ResourceAccess>,
    fill_spans: &mut Vec<FillAccessSpan>,
    fill_seeds: &mut Vec<FillSeedRead>,
    seeded_targets: &mut PacketTargetLedger,
) -> Result<(), RawDpcDecodeError> {
    // The cycle type selects how a rectangle's *content* is produced, not
    // whether the command is legal. Three independent authorities agree:
    //
    // - **fn64's own reference lane.** `fn64-render-reference`'s
    //   `raster/draw.rs:113-128` dispatches `G_FILLRECT` on cycle type and
    //   sends one/two-cycle rectangles to `draw_combined_fill_rectangle`
    //   (`draw.rs:223`), which runs them through the colour combiner with
    //   `shade`/`texel0`/`texel1` all zero. Only the `CycleType::Fill` arm
    //   uses the fill colour.
    //
    // - **RT64.** `RDP::fillRect` (`rt64_rdp.cpp:1033-1050`, pinned
    //   `5473732a`) reads `otherMode` only to decide the `lrx |= 3`/
    //   `lry |= 3` COPY/FILL rounding, then unconditionally calls
    //   `drawRect(ulx, uly, lrx, lry, 0, 0, 0, 0, false, extAlignment)`.
    //   The fill-colour *clear* is selected far downstream, at
    //   `rt64_framebuffer_renderer.cpp:1518-1519`, and only when
    //   `cycleType == G_CYC_FILL`; every other cycle type falls through to
    //   the ordinary raster shader. RT64 never refuses the command.
    //
    // - **The guest.** Measured on the real ROM at VI swap 2522
    //   (`docs/WM2000-FILLRECT-EVIDENCE.txt`): WM2000 stages four
    //   `SetOtherMode`s, all one-cycle, then issues 60 full-width
    //   `FillRectangle`s and **no `SetFillColor` at all**. It stages
    //   `SetCombine`/`SetPrimColor`/`SetEnvColor` instead. There is no
    //   fill colour because none is wanted; the rectangle's colour comes
    //   from the combiner.
    //
    // One- and two-cycle rectangles now run through the same combiner and
    // blender stages as texture rectangles, so they declare the bytes that
    // executor writes. The lower/right edge is exclusive in those modes;
    // applying that adjustment here as well as in the executor is required
    // because `fill_completed_writes` publishes every declared byte without
    // independently asking which pixels the raster touched.
    //
    // A `FillRectangle` before any `SetOtherMode` runs under the register's
    // power-on value (one-cycle; see `RdpState`'s `other_mode` doc). Copy
    // cycle is refused because it has no guaranteed public result.
    let other_mode = state.other_mode();
    match other_mode.cycle_type() {
        CycleType::Copy => {
            return Err(RawDpcDecodeError::InvalidCommand {
                location,
                reason: "G_FILLRECT in copy cycle has no guaranteed public result; use G_TEXRECT",
            })
        }
        CycleType::Fill | CycleType::OneCycle | CycleType::TwoCycle => {}
    }
    let Some(image) = state.color_image() else {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "FillRectangle requires staged SetColorImage",
        });
    };
    if other_mode.cycle_type() == CycleType::Fill && state.fill_color().is_none() {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "FillRectangle requires staged SetFillColor",
        });
    }
    if crate::ColorTargetFormat::try_from_rdp(image.format(), image.size()).is_err() {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "FillRectangle supports only 8-bit, RGBA16 or RGBA32 color images",
        });
    }
    let x0 = (u32::from(rectangle.upper_left_x) + 3) >> 2;
    let y0 = (u32::from(rectangle.upper_left_y) + 3) >> 2;
    let encoded_x1 = u32::from(rectangle.lower_right_x) >> 2;
    let encoded_y1 = u32::from(rectangle.lower_right_y) >> 2;
    if x0 > encoded_x1 || y0 > encoded_y1 {
        // Reversed fill bounds draw zero pixels on hardware and in
        // `fn64-render-reference` (`draw.rs`); declare no accesses.
        return Ok(());
    }
    let (x1, y1) = match other_mode.cycle_type() {
        CycleType::Fill => (encoded_x1, encoded_y1),
        CycleType::OneCycle | CycleType::TwoCycle => {
            let Some(x1) = encoded_x1.checked_sub(1) else {
                return Ok(());
            };
            let Some(y1) = encoded_y1.checked_sub(1) else {
                return Ok(());
            };
            if x0 > x1 || y0 > y1 {
                return Ok(());
            }
            (x1, y1)
        }
        CycleType::Copy => unreachable!("copy cycle was refused above"),
    };
    // **The scissor narrows what this command WRITES, so it must narrow what
    // the journal DECLARES.**
    //
    // Pinned RT64 intersects its current scissor with the draw rectangle
    // (`src/hle/rt64_rdp.cpp:1214-1223`, commit `f0728a2`), so a scissored
    // fill never touches pixels outside that intersection, and the executor
    // (`targets::execute_fill_rectangle`, via `clip_fill_rectangle`) now
    // does the same.
    //
    // Declaring the UNCLIPPED extent while executing the clipped one is
    // precisely the hazard this function's own doc names sixty lines above:
    // `fill_completed_writes` slices the full-extent buffer for every
    // declared range *without checking the raster touched it*, so a
    // declared-but-unpainted row would publish a real digest of whatever the
    // buffer held there and carry it into guest RDRAM. Declaration and
    // execution must agree on the geometry, and the scissor is part of that
    // geometry.
    //
    // `None` means no `SetScissor` has been staged, in which case the
    // consumer's honest widest bound is the whole target -- the same
    // fallback `texrect_scissor_or_full_target` supplies on the execute
    // side. The clip below is then a no-op, so an unscissored stream
    // declares exactly what it declared before this change.
    let full_extent = RenderTargetRectangle { x0, y0, x1, y1 };
    let Some(mut rectangle) = clip_rectangle_to_scissor(full_extent, state.scissor()) else {
        return Ok(());
    };
    if rectangle.x0 >= image.width() {
        return Ok(());
    }
    rectangle.x1 = rectangle.x1.min(image.width() - 1);
    // Match the framebuffer height bound in fn64-render-reference's raster/draw.rs.
    // A configured zero height still reaches ZeroExtent at use.
    if let Some(height) = state.color_target_height().filter(|&height| height > 0) {
        if rectangle.y0 >= height {
            return Ok(());
        }
        rectangle.y1 = rectangle.y1.min(height - 1);
    }
    // **A partial fill declares a READ of the colour image it is patching
    // into, so the pixels it does not paint have a real value.**
    //
    // A fill that covers the whole target needs no seed: every byte comes
    // from the command. A partial one does, and the alternative is the
    // fabricated zeros `targets/mod.rs` used to refuse the draw over --
    // measured, not assumed: admitting partial fills without this read made
    // the differential's `top-left-quadrant` report `wgpu: 0x0000` where
    // both the reference and the hand-derived key say `0xffff`.
    //
    // The oracle does exactly this. `fn64-render-reference` seeds its
    // target from guest RDRAM before rendering every raw-RDP task
    // (`backend/imp.rs:440-447` calling `framebuffer_io.rs:12-44`), fills
    // strictly inside the clipped rect, and writes the whole extent back.
    // Its untouched pixels are the pre-existing guest bytes, which is what
    // hardware gives: an N64 colour image is RDRAM, and the bytes outside a
    // fill are whatever was already there.
    //
    // `TmemLoadSource` is the purpose because it is the one the deferred
    // guest-read plan selects on -- `DeferredGuestReadPlan::try_from_journal`
    // (`fn64-render-ir/src/guest_read.rs`) keys purely on
    // `purpose == TmemLoadSource` and is otherwise resource-agnostic, and
    // `ResourceAccess::try_new` explicitly admits
    // `RdramResource::ColorFramebuffer` for it. Naming it `UploadSource`,
    // which reads more honestly, would make the plan skip the read and hand
    // the executor nothing. The narrower name is the load-bearing one here;
    // `docs/rt64/RT64-FILL-PARTIAL-SEED.md` records the seam.
    //
    // **Pushed BEFORE the write span, never inside it.** `fill_accesses`
    // re-checks that every access in a fill's recorded span is
    // `Write`/`RenderTarget`, and `plan_render_target_rows` records the span
    // starting at the next index, so a read pushed here stays outside it.
    // **Full extent of the TARGET, not "unchanged by the scissor clip".**
    //
    // The question a seed answers is "are there pixels of this colour image
    // that this command will not write", and that is a comparison against
    // the image, not against the pre-clip rectangle. Comparing to
    // `full_extent` instead was measured wrong: the differential's
    // `top-left-quadrant`, `single-pixel` and `last-column-last-row` cases
    // are unscissored, so the clip is a no-op and `rectangle == full_extent`
    // held for every one of them -- while each covers a small corner of an
    // 8x4 target and needs a seed badly.
    //
    // **The height is the host-configured one, and its absence is not an
    // error here.** `SetColorImage` carries no height (see
    // `RdpState::color_target_height`), and plenty of decode-only paths
    // never configure one. A fill that spans the full image width and
    // starts at row 0 with no known height is treated as covering the
    // target -- the same thing this planner assumed before seeds existed,
    // so those paths decode exactly as they did. Making the height
    // mandatory instead broke twenty-odd decode tests that legitimately
    // have none, which is how this arm got written.
    //
    // **A zero height declares no seed.** A degenerate target holds no
    // pixels to seed from, and the honest refusal for a fill against one is
    // the named downstream rejection the executor already produces
    // (`resize_to_zero_is_recorded_and_rejected_by_name_at_the_fill`), not
    // "color image lies outside installed RDRAM" raised while sizing a
    // zero-pixel read. Preempting it here replaced a specific diagnosis
    // with a misleading one, which is how this arm was found.
    let zero_target_height = state
        .color_target_height()
        .is_some_and(|height| height == 0);
    let key = match state.color_target_height().filter(|&height| height > 0) {
        Some(height) => Some(derive_color_target_key(location, image, height, layout)?),
        None => None,
    };
    if let Some(key) = key {
        refuse_rows_past_key(location, rectangle, key)?;
        refuse_unmatched_scissor_on_short_key(location, state, key)?;
    }
    // Against the key's rows, not the configured height: a buffer flush
    // against the end of RDRAM keys fewer rows (#374), and a fill of all of
    // them leaves nothing to seed.
    let covers_rows = match (state.color_target_height(), key) {
        (None, _) => true,
        (Some(_), Some(key)) => rectangle.y1 + 1 == key.extent().height(),
        (Some(_), None) => false,
    };
    let covers_target = rectangle.x0 == 0
        && rectangle.y0 == 0
        && rectangle.x1 + 1 == image.width()
        && covers_rows;
    // Only CycleType::Fill guarantees every pixel in the target is overwritten
    // unconditionally. OneCycle/TwoCycle combined fills run through alpha
    // compare, coverage, and blending, so alpha-rejected or blended pixels must
    // still observe pre-existing guest RDRAM bytes instead of fabricated zeros.
    let guaranteed_full_overwrite = covers_target && other_mode.cycle_type() == CycleType::Fill;
    let seed = if let Some(key) = key {
        let already_resident = seeded_targets.holds_current_bytes(state, key);
        seeded_targets.record(key);
        // The ABI synchronizes an overlapping deferred GPU surface in
        // full before capturing a seed. A smaller full clear still needs
        // that sync or superseding the resident discards its untouched tail.
        if already_resident
            || (guaranteed_full_overwrite && !state.partially_supersedes_resident(key))
        {
            None
        } else {
            Some(push_color_target_seed_access(
                location,
                key.range(),
                "destination rectangle exceeds the bounded resource-plan access count",
                planned,
            )?)
        }
    } else if zero_target_height || guaranteed_full_overwrite {
        None
    } else {
        // Decode-only fallback when no host target height was configured:
        // size the seed against the rectangle's last covered row.
        let height = rectangle.y1 + 1;
        let key = derive_color_target_key(location, image, height, layout)?;
        Some(push_color_target_seed_access(
            location,
            key.range(),
            "destination rectangle exceeds the bounded resource-plan access count",
            planned,
        )?)
    };
    fill_seeds.push(FillSeedRead {
        command_index,
        access_index: seed,
    });
    plan_render_target_rows(
        location,
        command_index,
        rectangle,
        image,
        layout,
        planned,
        fill_spans,
    )
}

/// The key stops at the last whole row resident in RDRAM (#374), so a
/// scissor-clipped rectangle reaching past it -- a missing row, or the
/// partial one the end of RDRAM cuts -- is refused by name before any access
/// is planned. Hardware discards those writes (N64brew, RDRAM Interface) and
/// `fn64-render-reference` commits only resident pixels, so this is a lane
/// gap, not a shared rejection.
fn refuse_rows_past_key(
    location: RawDpcCommandLocation,
    rectangle: RenderTargetRectangle,
    key: crate::targets::ColorTargetKey,
) -> Result<(), RawDpcDecodeError> {
    if rectangle.y1 >= key.extent().height() {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "destination rectangle covers a row past the last row resident in RDRAM",
        });
    }
    Ok(())
}

/// **Temporary lane gap (#399): remove when wgpu clips field parity and
/// fractional fill edges as the reference does.**
///
/// On a key cut short by the end of RDRAM (#374) -- every draw on such an
/// image was refused before -- a fill or texture rectangle is drawn only
/// under a scissor this executor clips exactly as `fn64-render-reference`
/// does (`raster/draw.rs`): whole-pixel edges, which every cycle type rounds
/// alike, and no field mode. Fractional fill edges and field parity are not
/// matched yet (#399), so a short key keeps those draws refused, not drawn
/// wrong.
fn refuse_unmatched_scissor_on_short_key(
    location: RawDpcCommandLocation,
    state: &RdpState,
    key: crate::targets::ColorTargetKey,
) -> Result<(), RawDpcDecodeError> {
    let short = state
        .color_target_height()
        .is_some_and(|height| key.extent().height() < height);
    let unmatched = state.scissor().is_some_and(|scissor| {
        scissor.mode() & 0b10 != 0
            || [
                scissor.upper_left_x(),
                scissor.upper_left_y(),
                scissor.lower_right_x(),
                scissor.lower_right_y(),
            ]
            .iter()
            .any(|edge| edge % 4 != 0)
    });
    if short && unmatched {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "destination rectangle on a colour image cut short by the end of RDRAM needs a scissor clip this executor does not match",
        });
    }
    Ok(())
}

fn derive_color_target_key(
    location: RawDpcCommandLocation,
    image: ColorImage,
    height: u32,
    layout: fn64_render_ir::PhysicalMemoryLayout,
) -> Result<crate::targets::ColorTargetKey, RawDpcDecodeError> {
    use crate::targets::TargetError;
    // An inherited `SetColorImage` carries the layout it was decoded under;
    // the key and its resident rows belong to this packet's RDRAM.
    let address = layout.address(image.address().get()).map_err(|_| {
        RawDpcDecodeError::InvalidCommand {
            location,
            reason: "color image lies outside installed RDRAM",
        }
    })?;
    let image = ColorImage::from_wire(image.format(), image.size(), image.width(), address);
    crate::targets::ColorTargetKey::bind_color_image(image, height).map_err(|error| {
        let reason = match error {
            TargetError::UnsupportedColorTargetFormat { .. } => "color image size has no byte width",
            TargetError::ZeroExtent { .. } | TargetError::ExtentOverflow { .. } => {
                "color image pixel count overflows"
            }
            TargetError::TargetByteLengthOverflow { .. }
            | TargetError::TargetAddressOverflow { .. } => "color image byte range overflows",
            TargetError::NoRowInInstalledRdram { .. } => {
                "color image has no whole row inside installed RDRAM"
            }
            _ => "color image lies outside installed RDRAM",
        };
        RawDpcDecodeError::InvalidCommand { location, reason }
    })
}

fn push_color_target_seed_access(
    location: RawDpcCommandLocation,
    range: fn64_render_ir::PhysicalRange,
    overflow_reason: &'static str,
    planned: &mut Vec<ResourceAccess>,
) -> Result<u32, RawDpcDecodeError> {
    if planned
        .len()
        .checked_add(1)
        .is_none_or(|accesses| accesses > MAX_RESOURCE_ACCESSES)
    {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: overflow_reason,
        });
    }
    let index =
        u32::try_from(planned.len()).map_err(|_| RawDpcDecodeError::ResourcePlanOverflow {
            workload: location.workload,
        })?;
    push_access(
        location.workload,
        planned,
        AccessMode::Read,
        AccessPurpose::TmemLoadSource,
        ResourceRegion::Rdram {
            resource: RdramResource::ColorFramebuffer,
            range,
        },
    )?;
    Ok(index)
}

/// Which declared guest read carries the colour-image seed for one admitted
/// `FillRectangle`, or `None` when the fill covers the whole target and
/// needs no seed.
///
/// Recorded per command rather than inferred at execute time: the executor
/// must be able to tell "this fill declared no seed because it is
/// full-extent" from "this fill declared a seed that failed to thread",
/// and only the decoder knows which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FillSeedRead {
    command_index: u32,
    access_index: Option<u32>,
}

/// Intersects a whole-pixel destination rectangle with the staged
/// scissor, in the scissor's own quarter-pixel domain, returning `None` when
/// nothing survives.
///
/// Uses [`crate::targets::RdpScissorRect`]'s own pixel accessors rather than
/// re-deriving the quarter-pixel rounding, so the decoder and the executor
/// round the scissor identically by construction instead of by two
/// agreeing-looking copies of `div_ceil`. The `ceil(q / 4)` rule is fn64's
/// own reading and is not independently confirmed against an allowed
/// hardware reference.
fn clip_rectangle_to_scissor(
    rectangle: RenderTargetRectangle,
    scissor: Option<crate::targets::RdpScissorRect>,
) -> Option<RenderTargetRectangle> {
    let Some(scissor) = scissor else {
        return Some(rectangle);
    };
    let RenderTargetRectangle { x0, y0, x1, y1 } = rectangle;
    // Half-open intersection, then back to this struct's inclusive edges.
    let first_x = x0.max(scissor.first_column());
    let limit_x = (x1 + 1).min(scissor.column_limit());
    let first_y = y0.max(scissor.first_row());
    let limit_y = (y1 + 1).min(scissor.row_limit());
    if first_x >= limit_x || first_y >= limit_y {
        return None;
    }
    Some(RenderTargetRectangle {
        x0: first_x,
        y0: first_y,
        x1: limit_x - 1,
        y1: limit_y - 1,
    })
}

/// Declares the exact ordered `ColorFramebuffer` write accesses one admitted
/// `TextureRectangle` covers, so the journal carries a write for the
/// composition layer to order against other writes to the target.
///
/// **Destination geometry only.** Nothing here reads TMEM, samples a texel,
/// or claims what the rectangle's *content* will be. The access run is
/// derived from the rasterized pixel extent clipped to the staged scissor and
/// target bounds, then declared through [`plan_render_target_rows`].
///
/// The extent is read off [`texture_rectangle::texture_rectangle_vertices`]
/// -- this crate's ported RT64 `drawTexRect`/`drawRect` -- rather than
/// re-derived from the wire fields, because copy-mode `lrx |= 3`/`lry |= 3`
/// mutation and fill/copy UL rounding live inside that function. A second
/// derivation of the same rectangle is exactly the drift
/// `ExactRawDpcPlanWriter::finish`'s access-for-access check exists to catch.
///
/// Computes the half-open destination pixel viewport and `(dx, dy)` origin
/// offset from `(ulx.floor(), uly.floor())` for one `TextureRectangle`.
///
/// - In `Copy` mode both RT64 (`ul &= !3; lr |= 3`) and `fn64-render-reference`
///   (`draw.rs:364-375`, `floor(ul)..=floor(lr)`) ignore fractional 10.2 bits
///   identically, so this delegates directly to `texture_rectangle_vertices`.
/// - In `OneCycle` / `TwoCycle` mode, `fn64-render-reference`
///   (`draw.rs:450-464`) includes every pixel whose center `(x + 0.5, y + 0.5)`
///   lies in `[ul, lr)`, i.e. `pixel_min(edge) = (edge - 0.5).ceil() =
///   (raw + 1) >> 2`, while measuring texcoord deltas from
///   `(ulx.floor(), uly.floor())` (`origin_offset = left - (ulx >> 2)` in
///   `{0, 1}`). For whole-pixel coordinates (`raw & 3 == 0`) this agrees
///   identically with RT64's `texture_rectangle_vertices`.
pub(crate) fn planned_texrect_viewport_and_origin_offset(
    rectangle: texture_rectangle::RawTextureRectangle,
    cycle_type: CycleType,
) -> Option<(fn64_render::RectViewportPixels, u32, u32)> {
    match cycle_type {
        CycleType::Copy | CycleType::Fill => {
            let vertices = texture_rectangle::texture_rectangle_vertices(rectangle, cycle_type)?;
            Some((vertices.viewport, 0, 0))
        }
        CycleType::OneCycle | CycleType::TwoCycle => {
            let left = (i32::from(rectangle.ulx()) + 1) >> 2;
            let top = (i32::from(rectangle.uly()) + 1) >> 2;
            let right = (i32::from(rectangle.lrx()) + 1) >> 2;
            let bottom = (i32::from(rectangle.lry()) + 1) >> 2;
            if right <= left || bottom <= top {
                return None;
            }
            let origin_x = i32::from(rectangle.ulx()) >> 2;
            let origin_y = i32::from(rectangle.uly()) >> 2;
            Some((
                fn64_render::RectViewportPixels {
                    left,
                    top,
                    right,
                    bottom,
                },
                (left - origin_x) as u32,
                (top - origin_y) as u32,
            ))
        }
    }
}

/// A zero-count span marks a proven empty intersection. Missing or unsupported
/// target state leaves the footprint unplanned so the downstream admission and
/// refusal paths still handle them.
#[allow(clippy::too_many_arguments)]
fn plan_texture_rectangle(
    location: RawDpcCommandLocation,
    command_index: u32,
    rectangle: texture_rectangle::RawTextureRectangle,
    layout: fn64_render_ir::PhysicalMemoryLayout,
    state: &RdpState,
    planned: &mut Vec<ResourceAccess>,
    fill_spans: &mut Vec<FillAccessSpan>,
    fill_seeds: &mut Vec<FillSeedRead>,
    seeded_targets: &mut PacketTargetLedger,
) -> Result<(), RawDpcDecodeError> {
    // Deliberately NOT gated on cycle type. The destination footprint this
    // planner declares is a function of the wire coordinates and the staged
    // `SetColorImage` only; the cycle type selects how the *content* is
    // produced (Copy blits the texel, one/two-cycle runs it through the color
    // combiner), which is the executor's concern, not the journal's. Gating
    // here on Copy/Fill was tried and reverted: it would have refused the
    // one-cycle texrects this crate's own fixtures carry, and no measurement
    // in this repo establishes which mode WM2000's title-screen texrects use.
    //
    // `texture_rectangle_vertices` reads `cycle_type` to decide copy-mode
    // `dsdx`/`lrx`/`lry` mutation and fill/copy UL rounding; before any
    // `SetOtherMode` that is the power-on register's one-cycle, the same
    // value the production adapter decodes the texrect's geometry against.
    let cycle_type = state.other_mode().cycle_type();
    // No staged `SetColorImage` means this texrect has no destination image
    // to write into, so it declares no write access and the stream still
    // decodes. This is NOT a silent no-op: the command is still admitted and
    // still rasters through the triangle path exactly as before this planner
    // existed; there is simply no `ColorFramebuffer` range to declare. A
    // decode refusal here would regress every already-decodable TMEM-then-
    // texrect stream that never staged a color image (this crate's own
    // `tmem_then_texrect_words` fixture is one).
    let Some(image) = state.color_image() else {
        return Ok(());
    };
    // Same narrow color-image subset `plan_fill` admits. An unsupported
    // format declares no write rather than failing the decode, for the same
    // reason as above -- the executor, not the journal, is where an
    // unexecutable texrect must be refused by name.
    if crate::ColorTargetFormat::try_from_rdp(image.format(), image.size()).is_err() {
        return Ok(());
    }
    let height = state.color_target_height().unwrap_or(u32::MAX);
    if height == 0 {
        // The executor reports ZeroExtent when it derives the color target key.
        return Ok(());
    }
    // Compute the destination footprint via the same shared helper the CPU and
    // GPU texrect executors use (`planned_texrect_viewport_and_origin_offset`),
    // so planned RDRAM write spans and rasterized pixels cannot drift.
    let Some((viewport, _, _)) = planned_texrect_viewport_and_origin_offset(rectangle, cycle_type)
    else {
        // Valid 0-pixel draw (e.g. reversed or sub-pixel-empty in OneCycle/TwoCycle):
        // record a zero-count span so downstream sees `PrimitiveClip::Empty` rather
        // than `TexrectDeclaredNoWrite`.
        let first_access_index =
            u32::try_from(planned.len()).map_err(|_| RawDpcDecodeError::ResourcePlanOverflow {
                workload: location.workload,
            })?;
        fill_spans.push(FillAccessSpan {
            command_index,
            first_access_index,
            count: 0,
        });
        return Ok(());
    };
    // The viewport is half-open at right and bottom, in signed pixels.
    if viewport.left < 0
        || viewport.top < 0
        || viewport.right <= viewport.left
        || viewport.bottom <= viewport.top
    {
        return Ok(());
    }
    let crate::targets::PrimitiveClip::Visible(bounds) =
        crate::targets::clip_texrect_pixel_bounds_for_cycle(
            (viewport.left as u32)..(viewport.right as u32),
            (viewport.top as u32)..(viewport.bottom as u32),
            state.scissor(),
            image.width(),
            height,
            cycle_type,
        )
    else {
        let first_access_index =
            u32::try_from(planned.len()).map_err(|_| RawDpcDecodeError::ResourcePlanOverflow {
                workload: location.workload,
            })?;
        fill_spans.push(FillAccessSpan {
            command_index,
            first_access_index,
            count: 0,
        });
        return Ok(());
    };
    let rectangle = RenderTargetRectangle {
        x0: bounds.left(),
        y0: bounds.top(),
        x1: bounds.right() - 1,
        y1: bounds.bottom() - 1,
    };
    let seed = if let Some(target_height) = state.color_target_height().filter(|&h| h > 0) {
        let key = derive_color_target_key(location, image, target_height, layout)?;
        refuse_rows_past_key(location, rectangle, key)?;
        refuse_unmatched_scissor_on_short_key(location, state, key)?;
        let already_resident = seeded_targets.holds_current_bytes(state, key);
        let planned_rows = if rectangle.x0 == 0 && rectangle.x1 + 1 == image.width() {
            1
        } else {
            usize::try_from(rectangle.y1 - rectangle.y0 + 1).expect("12-bit coordinates fit usize")
        };
        if planned
            .len()
            .checked_add(planned_rows + usize::from(!already_resident))
            .is_none_or(|accesses| accesses > MAX_RESOURCE_ACCESSES)
        {
            return Err(RawDpcDecodeError::InvalidCommand {
                location,
                reason: "destination rectangle exceeds the bounded resource-plan access count",
            });
        }
        seeded_targets.record(key);
        if already_resident {
            None
        } else {
            Some(push_color_target_seed_access(
                location,
                key.range(),
                "destination rectangle exceeds the bounded resource-plan access count",
                planned,
            )?)
        }
    } else {
        None
    };
    fill_seeds.push(FillSeedRead {
        command_index,
        access_index: seed,
    });
    plan_render_target_rows(
        location,
        command_index,
        rectangle,
        image,
        layout,
        planned,
        fill_spans,
    )
}

/// All eight raw RDP triangle opcodes (`0x08..=0x0f`: shaded/unshaded,
/// textured/untextured, depth/non-depth) are now executable by the CPU
/// rasterizer once `SetOtherMode`, `SetColorImage`, and target height are
/// staged.
fn raw_triangle_is_executable(_triangle: &triangle::RawTriangle) -> bool {
    true
}

/// **Diagnostic-only.** Counts, per named reason, every raw triangle
/// `plan_raw_triangle` declines to declare a write for -- the eight
/// `return Ok(())` arms that are silent by design. Nothing in the render
/// path reads these; they exist so a real ROM run can say WHICH silent
/// arm a frozen frame is falling into, instead of inferring it.
///
/// Dumped to stderr at process exit when `FN64_TRI_DROP_STATS` is set.
pub mod raw_triangle_drop_stats {
    use std::sync::atomic::{AtomicU64, Ordering};

    /// The named arms of `plan_raw_triangle`, in source order. Index 0
    /// (`depth_bit_set`) is retained at 0 for backward-compatible index layout
    /// now that all eight opcodes `0x08..=0x0f` are executable; index 1
    /// (`no_other_mode`) likewise, now that the other-modes register always
    /// holds a value (its power-on value before any `SetOtherMode`); index 7
    /// (`row_outside_rdram`) likewise, now that such a row is refused (#374).
    pub const REASONS: [&str; 9] = [
        "depth_bit_set",
        "no_other_mode",
        "fill_cycle",
        "no_color_image",
        "color_image_format",
        "no_target_height",
        "no_covered_rows",
        "row_outside_rdram",
        "ADMITTED",
    ];

    static COUNTS: [AtomicU64; 9] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];

    static TICKS: AtomicU64 = AtomicU64::new(0);

    pub(super) fn bump(index: usize) {
        COUNTS[index].fetch_add(1, Ordering::Relaxed);
        // Periodic self-report: the harness is a separate crate that does
        // not call into this module, so the dump has to come from here.
        // Every 100k decisions is ~1 line per few VI swaps on the real ROM.
        let tick = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        if tick % 100_000 == 0 && crate::diag_env::diag_env_present("FN64_TRI_DROP_STATS") {
            report(&format!("tick={tick}"));
        }
    }

    /// Current counts, in `REASONS` order.
    pub fn snapshot() -> [u64; 9] {
        let mut out = [0u64; 9];
        for (slot, counter) in out.iter_mut().zip(COUNTS.iter()) {
            *slot = counter.load(Ordering::Relaxed);
        }
        out
    }

    /// Admitted-triangle destination addresses: the `SetColorImage` address
    /// each admitted raw triangle declares its rows against, with a count.
    /// This is the measurement that distinguishes "triangles are drawn but
    /// into a buffer nobody scans out" from "triangles are drawn into the
    /// scanned-out buffer and something later discards them".
    static ADDRESSES: std::sync::Mutex<Option<std::collections::BTreeMap<u32, u64>>> =
        std::sync::Mutex::new(None);

    /// Whether each ADMITTED triangle carried the wire opcode's texture bit.
    ///
    /// Split out from `COUNTS` rather than added as two more `REASONS`
    /// because these are not drop reasons: every triangle counted here was
    /// admitted, and the two buckets sum to the `ADMITTED` count rather than
    /// partitioning the same total the drop reasons partition. Folding them
    /// into `REASONS` would make `total` double-count every admitted
    /// triangle and silently corrupt the percentage the whole report exists
    /// to state.
    ///
    /// This is the measurement named as the cheap next step in
    /// `docs/rt64/RT64-WM2000-INMATCH-GAPS.md` once admission was shown not to be
    /// the cause of flat-shaded models: it distinguishes "textured triangles
    /// are drawn but sample wrongly" from "the game issues untextured
    /// triangles here", which are different investigations and were not
    /// separable from the drop counters alone.
    static ADMITTED_TEXTURED: AtomicU64 = AtomicU64::new(0);
    static ADMITTED_UNTEXTURED: AtomicU64 = AtomicU64::new(0);

    pub(super) fn note_textured(textured: bool) {
        if textured {
            &ADMITTED_TEXTURED
        } else {
            &ADMITTED_UNTEXTURED
        }
        .fetch_add(1, Ordering::Relaxed);
    }

    /// The two admitted-triangle texture-bit counts, `(textured, untextured)`.
    pub fn textured_snapshot() -> (u64, u64) {
        (
            ADMITTED_TEXTURED.load(Ordering::Relaxed),
            ADMITTED_UNTEXTURED.load(Ordering::Relaxed),
        )
    }

    pub(super) fn note_address(address: u32) {
        let mut guard = ADDRESSES.lock().expect("address histogram poisoned");
        guard
            .get_or_insert_with(std::collections::BTreeMap::new)
            .entry(address)
            .and_modify(|count| *count += 1)
            .or_insert(1);
    }

    /// Prints the snapshot to stderr. Called by the harness, or by a test.
    pub fn report(tag: &str) {
        let counts = snapshot();
        let total: u64 = counts.iter().sum();
        eprintln!("[fn64-tri-drop] {tag} total={total}");
        for (name, count) in REASONS.iter().zip(counts.iter()) {
            if *count > 0 {
                eprintln!("[fn64-tri-drop]   {name} = {count}");
            }
        }
        // Reported separately and NEVER summed into `total`: these two
        // partition the ADMITTED bucket, not the whole decision stream.
        let (textured, untextured) = textured_snapshot();
        if textured > 0 || untextured > 0 {
            eprintln!(
                "[fn64-tri-drop]   of ADMITTED: textured = {textured}, untextured = {untextured}"
            );
        }
        if let Some(map) = ADDRESSES
            .lock()
            .expect("address histogram poisoned")
            .as_ref()
        {
            for (address, count) in map.iter() {
                eprintln!("[fn64-tri-drop]   admitted_target {address:#010x} = {count}");
            }
        }
    }
}

/// Declares the exact ordered `ColorFramebuffer` write accesses one admitted
/// raw triangle covers -- **one access per covered scanline** -- and records
/// the run as a [`FillAccessSpan`].
///
/// Not routed through [`plan_render_target_rows`], which takes a single
/// rectangle: a triangle's covered X range differs per scanline, so its rows
/// are N genuinely different ranges rather than N copies of one. Feeding it
/// the triangle's bounding box instead would declare, for every scanline,
/// every pixel between the leftmost and rightmost the triangle reaches
/// anywhere -- the exact over-declaration `plan_render_target_rows`' own
/// per-row rule exists to prevent, one level up.
///
/// **The row list is `triangle_span::covered_rows`, and so is the
/// rasterizer's.** That shared call is what makes the declaration honest:
/// there is no row here that the raster will skip and no row the raster
/// visits that is not here.
///
/// Declares nothing (and does not fail) when the triangle is outside the
/// admitted subset or when no compatible `SetColorImage` is staged -- the
/// same "decode succeeds, journal stays silent" shape
/// `plan_texture_rectangle` uses, because a triangle that declares no write
/// is exactly today's behaviour and must stay decodable. A scissor-visible
/// covered row past the colour key's last resident row (#374) is refused by
/// name, because this executor cannot place it. Hardware discards those
/// writes (N64brew, RDRAM Interface); modelling that is a lane gap, and
/// `fn64-render-reference` does not refuse here (its commit drops them).
#[allow(clippy::too_many_arguments)]
fn plan_raw_triangle(
    location: RawDpcCommandLocation,
    command_index: u32,
    triangle: &triangle::RawTriangle,
    layout: fn64_render_ir::PhysicalMemoryLayout,
    state: &RdpState,
    planned: &mut Vec<ResourceAccess>,
    fill_spans: &mut Vec<FillAccessSpan>,
    fill_seeds: &mut Vec<FillSeedRead>,
    seeded_targets: &mut PacketTargetLedger,
) -> Result<(), RawDpcDecodeError> {
    if !raw_triangle_is_executable(triangle) {
        raw_triangle_drop_stats::bump(0);
        return Ok(());
    }
    let other_mode = state.other_mode();
    // Fill cycle consults no combiner and no blender at all -- the RDP fills
    // with the fill colour through a path this executor does not implement
    // for triangles. Refused by declaring nothing rather than drawn as an
    // approximation.
    if matches!(other_mode.cycle_type(), CycleType::Fill) {
        raw_triangle_drop_stats::bump(2);
        return Ok(());
    }
    let Some(image) = state.color_image() else {
        raw_triangle_drop_stats::bump(3);
        return Ok(());
    };
    // The same narrow colour-image subset `plan_fill` and
    // `plan_texture_rectangle` admit.
    if crate::ColorTargetFormat::try_from_rdp(image.format(), image.size()).is_err() {
        raw_triangle_drop_stats::bump(4);
        return Ok(());
    }
    let bytes_per_pixel = image
        .size()
        .bytes_per_pixel()
        .expect("admitted color targets are byte-addressed");
    // **Height is bounded by installed RDRAM, not by a target extent.**
    // `SetColorImage` carries a width and no height, and the executor's own
    // extent (`configured_target_extent`) does not exist at decode time. So
    // the honest decode-time bound is "every row whose bytes are inside
    // installed RDRAM", derived below by `layout.range` refusing the first
    // row that is not. `MAX_RAW_TRIANGLE_ROWS` caps the walk itself so a
    // wildly out-of-range YL cannot make this loop unbounded.
    // **The row walk is bounded by the HOST-CONFIGURED target height**, the
    // same value `configured_target_extent` gives the executor. Without it
    // the only bound is installed RDRAM -- 4MB, hundreds of times the real
    // target -- and a triangle whose YL reaches past the last row declares
    // byte ranges outside the target, which `verify_accesses_inside` refuses
    // for the WHOLE PACKET rather than for the one triangle.
    //
    // Measured on the real ROM: WM2000 aborted after 280 VI swaps naming
    // "FillRectangle access #59". The defect predates the texture rung; it
    // was unreachable only because the decoder refused every triangle the
    // ROM emits.
    //
    // `None` (no `create` yet) declares nothing rather than guessing, the
    // same shape every other missing precondition above takes.
    let Some(height) = state.color_target_height() else {
        raw_triangle_drop_stats::bump(5);
        return Ok(());
    };
    let rows = triangle_span::covered_rows(triangle, image.width(), height);
    if rows.is_empty() {
        raw_triangle_drop_stats::bump(6);
        return Ok(());
    }
    let key = derive_color_target_key(location, image, height, layout)?;
    // The key stops at the last whole row resident in RDRAM (#374). A row
    // past it that the scissor still admits is a write this executor cannot
    // place, so it is refused by name. One the scissor removes writes
    // nothing on hardware or in `fn64-render-reference`
    // (`raster/draw.rs` clips spans to the scissor), so it is dropped from
    // the declaration with every other row past the key -- the executor
    // walks `covered_rows` against the same key height and visits exactly
    // the rows kept here.
    let key_rows = key.extent().height();
    // **Temporary lane gap (#403): remove when depth surfaces are keyed by
    // the Z image's own extent.** The depth workspace and durable Z surfaces
    // are looked up by the colour key's extent, so a key cut short by the end
    // of RDRAM would miss a full-height Z clear and seed zero depth. Every
    // draw on such a key was refused before #374; depth-tested ones still are.
    let wants_depth = other_mode.depth_compare_enabled() || other_mode.depth_update_enabled();
    if key_rows < height && wants_depth {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "raw depth-tested triangle on a colour image cut short by the end of RDRAM is not executed yet",
        });
    }
    // **Temporary lane gap (#380, #403).** A Z image that runs past the end
    // of RDRAM at the configured height can now have been cleared by a
    // short colour key, whose surface the full-height depth lookup never
    // matches, so it would seed zero depth where the reference reloads the
    // resident clear. Depth-tested draws against such a Z image are refused.
    let z_overhangs = state.z_image().is_some_and(|z| {
        u64::from(z.address().get()) + u64::from(image.width()) * u64::from(height) * 2
            > u64::from(layout.bytes())
    });
    if wants_depth && z_overhangs {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "raw depth-tested triangle whose Z image runs past the end of RDRAM is not executed yet",
        });
    }
    let scissor = state.scissor();
    if rows.iter().any(|row| {
        row.y >= key_rows
            && scissor.is_none_or(|scissor| scissor_may_admit_row(scissor, triangle, *row))
    }) {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "raw triangle covers a row past the last row resident in RDRAM",
        });
    }
    // **Temporary lane gap (#391): remove when the CPU raw-triangle raster
    // and this declaration clip to the scissor.**
    //
    // On a key cut short by the end of RDRAM, rows past it reach here only
    // when the scissor removes them, and the CPU raster draws the kept rows
    // without a scissor (#391). Before #374 every triangle on such a target
    // was refused, so unless the scissor leaves every kept row whole -- it
    // would also clip pixels this executor writes -- it stays refused,
    // never drawn unclipped. A full-height key is untouched.
    let rows: Vec<_> = rows.into_iter().filter(|row| row.y < key_rows).collect();
    if key_rows < height
        && scissor.is_some_and(|scissor| {
            !rows
                .iter()
                .all(|row| scissor_contains_row(scissor, triangle, *row))
        })
    {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "raw triangle on a colour image cut short by the end of RDRAM needs a scissor clip this executor does not apply",
        });
    }
    if rows.is_empty() {
        raw_triangle_drop_stats::bump(6);
        return Ok(());
    }
    let mut ranges = Vec::with_capacity(rows.len());
    for row in &rows {
        let range = row
            .y
            .checked_mul(image.width())
            .and_then(|pixel| pixel.checked_add(row.x0))
            .and_then(|pixel| pixel.checked_mul(bytes_per_pixel))
            .and_then(|offset| image.address().get().checked_add(offset))
            .and_then(|start| {
                let bytes = (row.x1 - row.x0).checked_mul(bytes_per_pixel)?;
                let end = start.checked_add(bytes)?;
                layout.range(start, end).ok()
            })
            .ok_or(RawDpcDecodeError::InvalidCommand {
                location,
                reason: "raw triangle covers a row outside installed RDRAM",
            })?;
        ranges.push(range);
    }
    let already_resident = seeded_targets.holds_current_bytes(state, key);
    let needs_seed = !already_resident;
    if planned
        .len()
        .checked_add(rows.len() + usize::from(needs_seed))
        .is_none_or(|accesses| accesses > MAX_RESOURCE_ACCESSES)
    {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "raw triangle exceeds the bounded resource-plan access count",
        });
    }
    seeded_targets.record(key);
    let seed = if needs_seed {
        Some(push_color_target_seed_access(
            location,
            key.range(),
            "raw triangle exceeds the bounded resource-plan access count",
            planned,
        )?)
    } else {
        None
    };
    fill_seeds.push(FillSeedRead {
        command_index,
        access_index: seed,
    });
    let first_access_index =
        u32::try_from(planned.len()).map_err(|_| RawDpcDecodeError::ResourcePlanOverflow {
            workload: location.workload,
        })?;
    for range in ranges {
        push_access(
            location.workload,
            planned,
            AccessMode::Write,
            AccessPurpose::RenderTarget,
            ResourceRegion::Rdram {
                resource: RdramResource::ColorFramebuffer,
                range,
            },
        )?;
    }
    let count = u32::try_from(planned.len() - first_access_index as usize).map_err(|_| {
        RawDpcDecodeError::ResourcePlanOverflow {
            workload: location.workload,
        }
    })?;
    debug_assert_eq!(
        count as usize,
        rows.len(),
        "plan_raw_triangle pushed a different number of accesses than it planned"
    );
    fill_spans.push(FillAccessSpan {
        command_index,
        first_access_index,
        count,
    });
    raw_triangle_drop_stats::note_address(image.address().get());
    // The wire opcode's own texture bit, read from the same `flags()` the
    // executor's binding equality check reads (`raw_triangle.rs:158`), at the
    // moment of admission -- so the count is over exactly the triangles that
    // went on to draw.
    raw_triangle_drop_stats::note_textured(triangle.flags().textured());
    raw_triangle_drop_stats::bump(8);
    Ok(())
}

/// Whether `scissor` can admit any sample of one covered triangle row, the
/// row test `fn64-render-reference`'s raw triangle walk makes
/// (`raster/draw.rs`, `draw_raw_rdp_triangle_impl`): field mode drops the
/// other parity, and a row counts only when one of its four sample rows lies
/// inside both the triangle's and the scissor's Y range, all compared in
/// eighth-pixel units. Horizontally a row is out only when its whole pixel
/// span misses the scissor, so a partly covered edge pixel still counts and
/// any doubt ends in a refusal rather than a dropped row.
fn scissor_may_admit_row(
    scissor: crate::targets::RdpScissorRect,
    triangle: &triangle::RawTriangle,
    row: triangle_span::CoveredRow,
) -> bool {
    let field = scissor.mode() & 0b10 != 0;
    let keep_odd = u32::from(scissor.mode() & 1);
    if field && row.y % 2 != keep_odd {
        return false;
    }
    let triangle_top = i64::from(triangle.yh()) * 2;
    let triangle_bottom = i64::from(triangle.yl()) * 2;
    let scissor_top = i64::from(scissor.upper_left_y()) * 2;
    let scissor_bottom = i64::from(scissor.lower_right_y()) * 2;
    let sampled = [1, 3, 5, 7].into_iter().any(|offset| {
        let sample = i64::from(row.y) * 8 + offset;
        (triangle_top..triangle_bottom).contains(&sample)
            && (scissor_top..scissor_bottom).contains(&sample)
    });
    let left = (u64::from(row.x0) * 4).max(u64::from(scissor.upper_left_x()));
    let right = (u64::from(row.x1) * 4).min(u64::from(scissor.lower_right_x()));
    sampled && left < right
}

/// Whether `scissor` leaves one covered triangle row whole: its parity is
/// kept in field mode, every sample row the triangle covers lies inside the
/// scissor's Y range, and every pixel of `[x0, x1)` lies inside its X range,
/// all in the units [`scissor_may_admit_row`] uses. When this holds, drawing
/// the row without a scissor writes exactly what the RDP would.
fn scissor_contains_row(
    scissor: crate::targets::RdpScissorRect,
    triangle: &triangle::RawTriangle,
    row: triangle_span::CoveredRow,
) -> bool {
    let field = scissor.mode() & 0b10 != 0;
    let keep_odd = u32::from(scissor.mode() & 1);
    if field && row.y % 2 != keep_odd {
        return false;
    }
    let triangle_rows = i64::from(triangle.yh()) * 2..i64::from(triangle.yl()) * 2;
    let scissor_rows =
        i64::from(scissor.upper_left_y()) * 2..i64::from(scissor.lower_right_y()) * 2;
    let samples_inside = [1, 3, 5, 7].into_iter().all(|offset| {
        let sample = i64::from(row.y) * 8 + offset;
        !triangle_rows.contains(&sample) || scissor_rows.contains(&sample)
    });
    samples_inside
        && u64::from(row.x0) * 4 >= u64::from(scissor.upper_left_x())
        && u64::from(row.x1) * 4 <= u64::from(scissor.lower_right_x())
}

/// One admitted command's whole-pixel destination rectangle in the staged
/// color image, already validated as forward-ordered and inside the image
/// width by its own caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderTargetRectangle {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

/// Declares the exact ordered `ColorFramebuffer` write accesses one admitted
/// destination rectangle covers, and records the run as a [`FillAccessSpan`].
///
/// Shared verbatim by `plan_fill` and `plan_texture_rectangle`: both commands
/// write the same resource through the same geometry, so a second copy of
/// this arithmetic would be a second, independent model of one fact -- the
/// divergence `ExactRawDpcPlanWriter::finish`'s access-for-access check
/// exists to catch. `reason` strings stay generic across both callers for
/// that reason; the command that failed is already named by `location`.
///
/// A full-image-width rectangle collapses to a single contiguous access; a
/// partial-width one declares N disjoint per-row ranges strided by the image
/// width, because collapsing those would declare untouched inter-row bytes as
/// written.
fn plan_render_target_rows(
    location: RawDpcCommandLocation,
    command_index: u32,
    rectangle: RenderTargetRectangle,
    image: ColorImage,
    layout: fn64_render_ir::PhysicalMemoryLayout,
    planned: &mut Vec<ResourceAccess>,
    fill_spans: &mut Vec<FillAccessSpan>,
) -> Result<(), RawDpcDecodeError> {
    let RenderTargetRectangle { x0, y0, x1, y1 } = rectangle;
    let bytes_per_pixel = image
        .size()
        .bytes_per_pixel()
        .expect("admitted color targets are byte-addressed");
    let row_bytes =
        (x1 - x0 + 1)
            .checked_mul(bytes_per_pixel)
            .ok_or(RawDpcDecodeError::InvalidCommand {
                location,
                reason: "destination rectangle row byte count overflows",
            })?;
    let planned_rows = if x0 == 0 && x1 + 1 == image.width() {
        1
    } else {
        usize::try_from(y1 - y0 + 1).expect("12-bit coordinates fit usize")
    };
    if planned
        .len()
        .checked_add(planned_rows)
        .is_none_or(|accesses| accesses > MAX_RESOURCE_ACCESSES)
    {
        return Err(RawDpcDecodeError::InvalidCommand {
            location,
            reason: "destination rectangle exceeds the bounded resource-plan access count",
        });
    }
    // Recorded before the push loop below and paired with `planned_rows`
    // after it, so the span this decoder publishes is derived from the same
    // loop that pushes the accesses -- never from a second, independent
    // derivation of the same math.
    let first_access_index =
        u32::try_from(planned.len()).map_err(|_| RawDpcDecodeError::ResourcePlanOverflow {
            workload: location.workload,
        })?;
    let rows: Box<dyn Iterator<Item = (u32, u32)>> = if planned_rows == 1 {
        Box::new(core::iter::once((y0, y1)))
    } else {
        Box::new((y0..=y1).map(|y| (y, y)))
    };
    for (first_y, last_y) in rows {
        let pixel = first_y
            .checked_mul(image.width())
            .and_then(|value| value.checked_add(x0))
            .ok_or(RawDpcDecodeError::InvalidCommand {
                location,
                reason: "destination rectangle pixel offset overflows",
            })?;
        let start = image
            .address()
            .get()
            .checked_add(pixel.checked_mul(bytes_per_pixel).ok_or(
                RawDpcDecodeError::InvalidCommand {
                    location,
                    reason: "destination rectangle byte offset overflows",
                },
            )?)
            .ok_or(RawDpcDecodeError::InvalidCommand {
                location,
                reason: "destination rectangle address overflows",
            })?;
        let rows = last_y - first_y + 1;
        let bytes = row_bytes
            .checked_mul(rows)
            .ok_or(RawDpcDecodeError::InvalidCommand {
                location,
                reason: "destination rectangle byte count overflows",
            })?;
        let end = start
            .checked_add(bytes)
            .ok_or(RawDpcDecodeError::InvalidCommand {
                location,
                reason: "destination rectangle range end overflows",
            })?;
        let range = layout
            .range(start, end)
            .map_err(|_| RawDpcDecodeError::InvalidCommand {
                location,
                reason: "destination rectangle writes outside installed RDRAM",
            })?;
        push_access(
            location.workload,
            planned,
            AccessMode::Write,
            AccessPurpose::RenderTarget,
            ResourceRegion::Rdram {
                resource: RdramResource::ColorFramebuffer,
                range,
            },
        )?;
    }
    let count = u32::try_from(planned.len() - first_access_index as usize).map_err(|_| {
        RawDpcDecodeError::ResourcePlanOverflow {
            workload: location.workload,
        }
    })?;
    debug_assert_eq!(
        count as usize, planned_rows,
        "plan_render_target_rows pushed a different number of accesses than it planned"
    );
    fill_spans.push(FillAccessSpan {
        command_index,
        first_access_index,
        count,
    });
    Ok(())
}

fn push_access(
    workload: WorkloadIdentity,
    accesses: &mut Vec<ResourceAccess>,
    mode: AccessMode,
    purpose: AccessPurpose,
    region: ResourceRegion,
) -> Result<(), RawDpcDecodeError> {
    let id = u32::try_from(accesses.len())
        .map_err(|_| RawDpcDecodeError::ResourcePlanOverflow { workload })?;
    accesses.push(ResourceAccess::try_new(
        OperationId::new(id),
        mode,
        purpose,
        region,
    )?);
    Ok(())
}

#[cfg(test)]
mod tests;
