//! Typed texture-memory register state and raw RDP wire decoding.
//!
//! Field widths, opcodes, and command ordering come from the public SGI
//! *Nintendo 64 RDP Command Summary*, Tables 1, 3, and 6–10. Strict TLUT
//! command admission additionally follows the public libultra `gbi.h`
//! `gDPLoadTLUTCmd` macro shape. The owned-source and transactional boundaries
//! are fn64's [`docs/DESIGN.md`](../../../../docs/DESIGN.md) M4.0 mechanism and
//! [`docs/RENDER-WGPU-PORT-PLAN.md`](../../../../docs/RENDER-WGPU-PORT-PLAN.md)
//! M4.1 scope. M4.2.0's transfer-word/effect-union split follows public
//! Programming Manual section 13.9; undefined word padding is never promoted
//! to defined texture content. The load TILE's size selects the engine
//! (`wire.rs` `transfer_layout`). A 32-bit image through a 32-bit tile
//! transfers in split banks: each 64-bit source word (two texels) fills one
//! four-byte slot of each 2 KiB half, R/G low and B/A high, so consecutive
//! words pack two slots per TMEM word, rows stride `line * 8` bytes per
//! half, and odd rows exchange slot pairs (`types.rs` `SplitBankSlot`, after
//! paraLLEl-RDP `update_tmem_32` and RT64 `tmemAdvance = 0x4`). Through a
//! 16-bit tile it loads linearly, two source words per TMEM word with the
//! later kept (`MirroredLinear64`, after paraLLEl `update_tmem_16`). The
//! reference agrees on these loads. A mirrored block advancing T is a
//! temporary wgpu gap and still takes the reference's split-bank path.
//! A 16-bit YUV image through a YUV tile splits like RGBA32, chroma low and
//! luma high (Manual 13.8, Figure 13.8.6). TLUT's destination transfer-plan
//! geometry (M4.3.1) and physical-lane mask (M4.3.1b) are frozen. Each
//! transfer word's defined destination-byte mask is a distinct, checked fact
//! from its defined source-byte mask -- equal by construction for Block/Tile,
//! but not for TLUT, whose 2 captured source bytes quadricate into 8 defined
//! destination bytes. The production raw-DPC executor maps checked transfer
//! words into one packet-local physical TMEM transaction, retaining
//! intermediate post-images for draws and publishing durable state after guest
//! commit. M4.3.3a's [`texel`] module adds a
//! format-neutral raw texel carrier reusable by later CI/TLUT and YUV
//! layers, plus a pure, allocation-free decoder for the standard direct
//! pairs (RGBA16, RGBA32, IA4, IA8, IA16, I4, I8) and the RGBA4/8 and I16
//! aliases. M4.3.3b adds CI4/CI8 index normalization, the CI16 alias,
//! typed disabled/RGBA16/IA16 TLUT resolution, canonical lookup values, and
//! caller-supplied 16-bit entry decode; it deliberately performs no physical
//! TMEM read or validity/generation check. M4.3.3c's [`read`] module binds
//! those pure decoders to durable physical TMEM, explicit caller-owned
//! first-row parity, complete validity footprints, one state/generation
//! snapshot, and the conservative canonical all-eight-valid/equal TLUT
//! subset. Partial/unequal sample-lane behavior remains deferred to hardware
//! measurement. It performs no coordinate normalization, sampling, filtering,
//! cache, GPU, or production work. M4.3.3d's [`sample`] module adds the
//! integer-only point path from already-quantized signed S10.5 coordinates to
//! that reader. M4.3.3e exposes the containing cell's exact five-bit fractions,
//! independently addresses its four semantic corners, and can gather all four
//! through the same reader. Production raster selection now routes OtherMode's
//! Point, three-nearest Bilinear, and four-corner Average encodings through
//! those shared mechanisms; Reserved refuses by name. Every lane preserves
//! explicit caller-owned first-row parity and does not combine colors or relax
//! unequal TLUT banks. RT64 is not hardware authority for this module.

mod gpu_projection;
mod physical;
mod read;
#[cfg(test)]
mod read_address_properties;
mod sample;
#[cfg(test)]
mod split_bank_geometry_tests;
mod state;
mod texel;
mod types;
mod wire;

pub(crate) use types::tlut_source_stride;

pub(crate) use gpu_projection::{TLUT_MODE_DISABLED, TLUT_MODE_IA16, TLUT_MODE_RGBA16};
pub use gpu_projection::{
    project_committed_tmem, project_tmem, TileBindingParams, TmemGpuProjection,
    TILE_BINDING_PARAMS_BYTES, TMEM_BYTE_WORDS, TMEM_VALIDITY_WORDS,
};
pub(crate) use physical::SavedPhysicalTmem;
pub(crate) use physical::{
    DeferredPhysicalTmemSuccessor, HlePhysicalTmemShadow, PendingTmemPrefixImage,
    TmemPrefixSnapshot,
};
pub use physical::{
    PendingTmemTransaction, PhysicalTmemError, PhysicalTmemPacketTransaction, PhysicalTmemState,
    PhysicalTmemStateIdentity, PhysicalTmemTransactionIdentity,
};
#[cfg(test)]
pub(crate) use read::proposed_identity_for_test;
pub(crate) use read::power_on_byte;
#[cfg(test)]
pub(crate) use read::read_texel;
pub use read::{
    AddressedTmemTexel, BoundPreparedTexelReader, PhysicalTexelReadError, PreparedTexelReader,
    ProposedTmemImageIdentity, TmemByteSource, TmemFirstRowParity, TmemSnapshotIdentity,
};
#[cfg(test)]
pub(crate) use sample::{
    filter_three_nearest_committed_cell, gather_committed_texture_cell, sample_committed_point,
    sample_point,
};
#[cfg(test)]
pub(crate) use sample::PointSampleError;
pub use sample::{
    PointSampleCoordinates, PointSampleRequest, PreparedTextureSampler, TextureCoordinateS10_5,
    TextureSampleError,
};
pub(crate) use sample::BoundPreparedTextureSampler;
#[cfg(all(test, feature = "host-gpu-tests"))]
pub use sample::TextureCellCorner;
pub use state::TmemState;
pub use texel::{
    decode_direct_texel, decode_tlut_entry, resolve_indexed_texel, unpack_ci4_texel, Ci4Palette,
    Ci4PaletteError, Ci4UnpackError, DecodedTexel, DirectTexelDecodeError,
    IndexedTexelResolveError, RawTexel, RawTexelError, ResolvedIndexedTexel, TexelColumnParity,
    TlutEntryDecodeError, TlutLookup,
};
pub use types::{
    TextureImage, TileAddressMode, TileCoordinate, TileDescriptor, TileIndex, TileSize,
    TlutEntryCount, TmemDxt, TmemLoad, TmemLoadContract, TmemLoadDestinationPlan, TmemLoadEpoch,
    TmemLoadKind, TmemLoadSourceIdentity, TmemLoadSourcePlan, TmemTransferLayout,
    TmemTransferPhysicalWord, TmemTransferPlan, TmemTransferWord, TmemTransferWordCount,
    TmemTransferWordIndex, TmemWordAddress,
};

pub(crate) use types::TmemLoadNoOp;
#[cfg(test)]
pub(crate) use types::TmemLoadNoOpRule;
pub(crate) use wire::{
    decode_tmem_command, decode_tmem_command_for_hle, TmemCommand, TmemSourcePlanStart, LOAD_BLOCK,
    LOAD_SYNC, LOAD_TILE, LOAD_TLUT, SET_TEXTURE_IMAGE, SET_TILE, SET_TILE_SIZE,
};
