use core::num::{NonZeroU16, NonZeroU64};

pub(crate) use fn64_render_ir::TmemLoadNoOpRule;
use fn64_render_ir::{
    JournalIdentity, OperationId, PhysicalAddress, PhysicalMemoryLayout, SubmissionIdentity,
    TmemLoadSpan, TmemRange, WorkloadIdentity,
};

use crate::{ImageFormat, PixelSize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileIndex(u8);

impl TileIndex {
    pub fn try_new(index: u8) -> Result<Self, &'static str> {
        (index < 8)
            .then_some(Self(index))
            .ok_or("tile index is outside the eight RDP tile slots")
    }

    pub const fn get(self) -> u8 {
        self.0
    }

    pub(crate) const fn array_index(self) -> usize {
        self.0 as usize
    }

    /// The tile `offset` slots later, wrapping within the eight slots as
    /// the RDP's three-bit tile arithmetic does.
    pub(crate) const fn wrapping_add(self, offset: u8) -> Self {
        Self(self.0.wrapping_add(offset) & 7)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemWordAddress(u16);

impl fn64_runtime::state_codec::StateCodec for TmemWordAddress {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
    }
    fn decode(
        input: &mut fn64_runtime::state_codec::StateReader<'_>,
    ) -> Result<Self, fn64_runtime::state_codec::StateDecodeError> {
        let raw = u16::decode(input)?;
        Self::try_new(raw).map_err(|_| fn64_runtime::state_codec::StateDecodeError::InvalidValue {
            what: "TMEM word address",
            value: u64::from(raw),
        })
    }
    fn shape(out: &mut String) {
        out.push_str("TmemWordAddress{0:u16,}");
    }
}

impl TmemWordAddress {
    pub fn try_new(word: u16) -> Result<Self, &'static str> {
        (word < 512)
            .then_some(Self(word))
            .ok_or("TMEM word address exceeds the public nine-bit field")
    }

    pub const fn get(self) -> u16 {
        self.0
    }

    pub const fn byte_address(self) -> u16 {
        self.0 * 8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileCoordinate(u16);

impl fn64_runtime::state_codec::StateCodec for TileCoordinate {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
    }
    fn decode(
        input: &mut fn64_runtime::state_codec::StateReader<'_>,
    ) -> Result<Self, fn64_runtime::state_codec::StateDecodeError> {
        let raw = u16::decode(input)?;
        Self::try_new(raw).map_err(|_| fn64_runtime::state_codec::StateDecodeError::InvalidValue {
            what: "tile coordinate",
            value: u64::from(raw),
        })
    }
    fn shape(out: &mut String) {
        out.push_str("TileCoordinate{0:u16,}");
    }
}

impl TileCoordinate {
    pub fn try_new(raw: u16) -> Result<Self, &'static str> {
        (raw < 4096)
            .then_some(Self(raw))
            .ok_or("tile coordinate exceeds the public 12-bit field")
    }

    pub const fn raw(self) -> u16 {
        self.0
    }

    pub const fn integer(self) -> u16 {
        self.0 >> 2
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemDxt(u16);

impl TmemDxt {
    pub fn try_new(raw: u16) -> Result<Self, &'static str> {
        (raw < 4096)
            .then_some(Self(raw))
            .ok_or("LoadBlock DXT exceeds the public 12-bit field")
    }

    pub const fn get(self) -> u16 {
        self.0
    }
}

/// Transfer length from inclusive ten-bit S endpoints. CI lookup remains eight-bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TlutEntryCount(NonZeroU16);

impl TlutEntryCount {
    pub fn try_new(entries: u16) -> Result<Self, &'static str> {
        let entries = NonZeroU16::new(entries).ok_or("LoadTLUT entry count is zero")?;
        (entries.get() <= 1024)
            .then_some(Self(entries))
            .ok_or("LoadTLUT entry count exceeds the ten-bit source span")
    }

    pub const fn get(self) -> u16 {
        self.0.get()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureImage {
    format: ImageFormat,
    size: PixelSize,
    width: u16,
    address: PhysicalAddress,
    packet_layout: PhysicalMemoryLayout,
}

impl fn64_runtime::state_codec::StateCodec for TextureImage {
    fn encode(&self, out: &mut Vec<u8>) {
        let Self { format, size, width, address, packet_layout } = self;
        format.encode(out);
        size.encode(out);
        width.encode(out);
        crate::state::save_codec::encode_address(*address, out);
        crate::state::save_codec::encode_layout(*packet_layout, out);
    }
    fn decode(
        input: &mut fn64_runtime::state_codec::StateReader<'_>,
    ) -> Result<Self, fn64_runtime::state_codec::StateDecodeError> {
        use fn64_runtime::state_codec::StateCodec;
        Ok(Self {
            format: StateCodec::decode(input)?,
            size: StateCodec::decode(input)?,
            width: StateCodec::decode(input)?,
            address: crate::state::save_codec::decode_address(input)?,
            packet_layout: crate::state::save_codec::decode_layout(input)?,
        })
    }
    fn shape(out: &mut String) {
        use crate::state::save_codec::{ADDRESS_SHAPE, LAYOUT_SHAPE};
        out.push_str("TextureImage{");
        <(ImageFormat, PixelSize, u16)>::shape(out);
        out.push_str(ADDRESS_SHAPE);
        out.push_str(LAYOUT_SHAPE);
        out.push('}');
    }
}

impl TextureImage {
    pub(crate) const fn from_wire(
        format: ImageFormat,
        size: PixelSize,
        width: u16,
        address: PhysicalAddress,
        packet_layout: PhysicalMemoryLayout,
    ) -> Self {
        Self {
            format,
            size,
            width,
            address,
            packet_layout,
        }
    }

    pub(crate) const fn packet_layout(self) -> PhysicalMemoryLayout {
        self.packet_layout
    }

    pub const fn format(self) -> ImageFormat {
        self.format
    }

    pub const fn size(self) -> PixelSize {
        self.size
    }

    pub const fn width(self) -> u16 {
        self.width
    }

    /// The 24-bit bus address. Only a load's checked source range proves
    /// that the addressed bytes are backed by the packet's RDRAM.
    pub const fn address(self) -> PhysicalAddress {
        self.address
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TileAddressMode {
    mirror: bool,
    clamp: bool,
}

fn64_runtime::state_struct!(TileAddressMode { mirror, clamp });

impl TileAddressMode {
    /// Builds the mode from already-decoded mirror/clamp flags, for callers
    /// holding `fn64_render`'s neutral `NeutralTileAddressMode` mirror
    /// rather than the raw two-bit wire field. Same two flags,
    /// already separated by the decoder -- not a second decode.
    pub const fn from_mirror_clamp(mirror: bool, clamp: bool) -> Self {
        Self { mirror, clamp }
    }

    pub(crate) const fn from_wire(value: u8) -> Self {
        Self {
            mirror: value & 1 != 0,
            clamp: value & 2 != 0,
        }
    }

    pub const fn mirror(self) -> bool {
        self.mirror
    }

    pub const fn clamp(self) -> bool {
        self.clamp
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileDescriptor {
    format: ImageFormat,
    size: PixelSize,
    line_words: u16,
    tmem: TmemWordAddress,
    palette: u8,
    t: TileAddressMode,
    mask_t: u8,
    shift_t: u8,
    s: TileAddressMode,
    mask_s: u8,
    shift_s: u8,
}

fn64_runtime::state_struct!(TileDescriptor {
    format, size, line_words, tmem, palette, t, mask_t, shift_t, s, mask_s, shift_s,
});

impl TileDescriptor {
    /// Builds a descriptor from already-decoded parts, for callers holding
    /// `fn64_render`'s neutral `NeutralTileDescriptor` mirror rather than
    /// the raw wire words.
    ///
    /// Identical field set and identical argument order to
    /// [`Self::from_wire`] -- deliberately the same shape, so the two
    /// cannot drift into describing different tiles. `from_wire` stays
    /// crate-private (it is the decoder's own seam); this one is public
    /// because the neutral mirrors cross a crate boundary.
    #[allow(clippy::too_many_arguments)]
    pub const fn from_neutral_parts(
        format: ImageFormat,
        size: PixelSize,
        line_words: u16,
        tmem: TmemWordAddress,
        palette: u8,
        t: TileAddressMode,
        mask_t: u8,
        shift_t: u8,
        s: TileAddressMode,
        mask_s: u8,
        shift_s: u8,
    ) -> Self {
        Self::from_wire(
            format, size, line_words, tmem, palette, t, mask_t, shift_t, s, mask_s, shift_s,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) const fn from_wire(
        format: ImageFormat,
        size: PixelSize,
        line_words: u16,
        tmem: TmemWordAddress,
        palette: u8,
        t: TileAddressMode,
        mask_t: u8,
        shift_t: u8,
        s: TileAddressMode,
        mask_s: u8,
        shift_s: u8,
    ) -> Self {
        Self {
            format,
            size,
            line_words,
            tmem,
            palette,
            t,
            mask_t,
            shift_t,
            s,
            mask_s,
            shift_s,
        }
    }

    pub const fn format(self) -> ImageFormat {
        self.format
    }

    pub const fn size(self) -> PixelSize {
        self.size
    }

    pub const fn line_words(self) -> u16 {
        self.line_words
    }

    pub const fn tmem(self) -> TmemWordAddress {
        self.tmem
    }

    pub const fn palette(self) -> u8 {
        self.palette
    }

    pub const fn s_mode(self) -> TileAddressMode {
        self.s
    }

    pub const fn t_mode(self) -> TileAddressMode {
        self.t
    }

    pub const fn mask_s(self) -> u8 {
        self.mask_s
    }

    pub const fn mask_t(self) -> u8 {
        self.mask_t
    }

    pub const fn shift_s(self) -> u8 {
        self.shift_s
    }

    pub const fn shift_t(self) -> u8 {
        self.shift_t
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileSize {
    low_s: TileCoordinate,
    low_t: TileCoordinate,
    high_s: TileCoordinate,
    high_t: TileCoordinate,
}

fn64_runtime::state_struct!(TileSize { low_s, low_t, high_s, high_t });

impl TileSize {
    /// Neutral-mirror counterpart to [`Self::from_wire`]; see
    /// [`TileDescriptor::from_neutral_parts`] for why this pair exists.
    pub const fn from_coordinates(
        low_s: TileCoordinate,
        low_t: TileCoordinate,
        high_s: TileCoordinate,
        high_t: TileCoordinate,
    ) -> Self {
        Self::from_wire(low_s, low_t, high_s, high_t)
    }

    pub(crate) const fn from_wire(
        low_s: TileCoordinate,
        low_t: TileCoordinate,
        high_s: TileCoordinate,
        high_t: TileCoordinate,
    ) -> Self {
        Self {
            low_s,
            low_t,
            high_s,
            high_t,
        }
    }

    pub const fn low_s(self) -> TileCoordinate {
        self.low_s
    }

    pub const fn low_t(self) -> TileCoordinate {
        self.low_t
    }

    pub const fn high_s(self) -> TileCoordinate {
        self.high_s
    }

    pub const fn high_t(self) -> TileCoordinate {
        self.high_t
    }

    /// LoadTile's transferred extent, or why the command moves nothing.
    ///
    /// paraLLEl-RDP `rdp_renderer.cpp` `Renderer::load_tile` (pinned
    /// 388d70f, lines 3113-3122), "Detect noop cases": a Tile-mode load whose
    /// integer high T is below its integer low T returns before
    /// `load_tile_iteration`, and the width is the 12-bit wrapped
    /// `((sh >> 2) - (sl >> 2) + 1) & 0xfff`, a no-op when zero. Both
    /// returns precede the tile-size update in `load_tile_iteration` (line
    /// 3226), so a no-op leaves the tile's size unchanged.
    ///
    /// An inverted S that does not wrap to zero is a real load: the width
    /// wraps to 3074..=4095 texels and rows start at the integer low S
    /// (`load_tile_iteration`, lines 3406-3408). Rows that wide exceed
    /// TMEM, and this lane writes them through the same 512-word wrap as
    /// every other load. paraLLEl-RDP instead drops a load whose estimated
    /// per-line TMEM footprint exceeds 2 KiB when the whole load exceeds
    /// 4 KiB (its "Pure insanity" `LOGE`, lines 3192-3197). That drop is
    /// paraLLEl-RDP's implementation limit, not a hardware rule, and this
    /// lane does not mirror it.
    pub(crate) fn load_tile_extent(self) -> Result<TmemLoadSpan, TmemLoadNoOpRule> {
        TmemLoadSpan::tile(
            self.low_s.raw(),
            self.low_t.raw(),
            self.high_s.raw(),
            self.high_t.raw(),
        )
    }
}

/// LoadBlock's inclusive texel count, 1..=2048.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LoadBlockTexelCount(NonZeroU16);

impl LoadBlockTexelCount {
    /// paraLLEl-RDP `rdp_renderer.cpp` `Renderer::load_tile` (pinned
    /// 388d70f, lines 3123-3128): Block mode counts `(sh - sl + 1) & 0xfff`
    /// on the raw 12-bit S fields and returns before any TMEM write or
    /// tile-size update when the count is zero or above 2048. An inverted
    /// span is therefore a no-op unless `sl - sh >= 2049`, where it wraps to
    /// a real count of `4097 - (sl - sh)` texels read from `sl` onward.
    /// libdragon's `rdpq_debug.c` validator (trunk e356bf3f) reports more
    /// than 2048 texels as an error ("cannot load more than 2048 texels at
    /// once"), not as a crash.
    pub(crate) fn from_wire(
        source_s: TileCoordinate,
        high_s: TileCoordinate,
    ) -> Result<Self, TmemLoadNoOpRule> {
        TmemLoadSpan::block_texels(source_s.raw(), high_s.raw()).map(Self)
    }

    pub(crate) const fn get(self) -> NonZeroU16 {
        self.0
    }
}

/// A decoded LoadTile or LoadBlock that moves no texels: no TMEM write, no
/// tile-size update, no epoch consumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TmemLoadNoOp {
    tile: TileIndex,
    rule: TmemLoadNoOpRule,
}

impl TmemLoadNoOp {
    pub(crate) const fn new(tile: TileIndex, rule: TmemLoadNoOpRule) -> Self {
        Self { tile, rule }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn tile(self) -> TileIndex {
        self.tile
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn rule(self) -> TmemLoadNoOpRule {
        self.rule
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemLoadEpoch(NonZeroU64);

fn64_runtime::state_struct!(TmemLoadEpoch { 0 });

impl TmemLoadEpoch {
    pub(crate) const fn new(epoch: NonZeroU64) -> Self {
        Self(epoch)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemLoadSourceIdentity {
    workload: WorkloadIdentity,
    journal: JournalIdentity,
    submission: SubmissionIdentity,
    memory_layout: PhysicalMemoryLayout,
}

impl TmemLoadSourceIdentity {
    pub(crate) const fn new(
        workload: WorkloadIdentity,
        journal: JournalIdentity,
        submission: SubmissionIdentity,
        memory_layout: PhysicalMemoryLayout,
    ) -> Self {
        Self {
            workload,
            journal,
            submission,
            memory_layout,
        }
    }

    pub const fn workload(self) -> WorkloadIdentity {
        self.workload
    }

    pub const fn journal(self) -> JournalIdentity {
        self.journal
    }

    pub const fn submission(self) -> SubmissionIdentity {
        self.submission
    }

    pub const fn memory_layout(self) -> PhysicalMemoryLayout {
        self.memory_layout
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemLoadSourcePlan {
    identity: TmemLoadSourceIdentity,
    source_access_identity: JournalIdentity,
    first_access_index: u32,
    first_operation: OperationId,
    access_count: u16,
    total_bytes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemLoadDestinationPlan {
    identity: TmemLoadSourceIdentity,
    source_access_identity: JournalIdentity,
    destination_access_identity: JournalIdentity,
    first_access_index: u32,
    first_operation: OperationId,
    access_count: u16,
    total_bytes: u32,
}

impl TmemLoadDestinationPlan {
    pub(crate) const fn new(
        identity: TmemLoadSourceIdentity,
        source_access_identity: JournalIdentity,
        destination_access_identity: JournalIdentity,
        first_access_index: u32,
        first_operation: OperationId,
        access_count: u16,
        total_bytes: u32,
    ) -> Self {
        Self {
            identity,
            source_access_identity,
            destination_access_identity,
            first_access_index,
            first_operation,
            access_count,
            total_bytes,
        }
    }

    pub const fn identity(self) -> TmemLoadSourceIdentity {
        self.identity
    }

    pub const fn source_access_identity(self) -> JournalIdentity {
        self.source_access_identity
    }

    pub const fn destination_access_identity(self) -> JournalIdentity {
        self.destination_access_identity
    }

    pub const fn first_access_index(self) -> u32 {
        self.first_access_index
    }

    pub const fn first_operation(self) -> OperationId {
        self.first_operation
    }

    pub const fn access_count(self) -> u16 {
        self.access_count
    }

    pub const fn total_bytes(self) -> u32 {
        self.total_bytes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TmemTransferLayout {
    Linear64,
    SplitBanks64,
    /// A 32-bit image through a 16-bit load tile: the 16-bit engine advances
    /// one TMEM word per two 64-bit source words, so source words `2k` and
    /// `2k + 1` both land, whole and linear, on row word `k`, and the later
    /// one wins. paraLLEl-RDP `tmem_update.comp` `update_tmem_16`
    /// (`vram_size - tmem_size == 1`, lines 405-412: "we will get mirrored
    /// writes here", `iteration_offset += 8` when the odd word exists).
    MirroredLinear64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TmemTransferGeometry {
    destination_word: u16,
    row_advance: u16,
    odd_row_exchange: bool,
    physical: TmemTransferPhysicalWord,
}

impl TmemTransferGeometry {
    pub(crate) const fn destination_word(self) -> u16 {
        self.destination_word
    }

    pub(crate) const fn row_advance(self) -> u16 {
        self.row_advance
    }

    pub(crate) const fn odd_row_exchange(self) -> bool {
        self.odd_row_exchange
    }

    pub(crate) const fn physical(self) -> TmemTransferPhysicalWord {
        self.physical
    }
}

/// Projects a LoadTLUT destination word by wrapping across the full
/// 512-word (4096-byte) TMEM domain, matching this repository's own prior
/// `write_tlut` precedent (`fn64-render-reference/src/gbi/state.rs`):
/// `write_tlut`'s `physical_byte`/`write_byte` path masks the destination
/// byte offset against the *full* TMEM byte domain (`TMEM_BYTES - 1`,
/// i.e. `& 4095`), so word 511's successor is word 0, not word 256. The
/// allowed MIT RT64 reference (pinned commit 5473732,
/// `src/hle/rt64_rdp.cpp` lines 400-437) projects LoadTLUT destination
/// words the same way, through its `RDP_TMEM_MASK8` (`4095`) full-domain
/// byte mask.
///
/// This is an explicit RT64/reference-precedent parity policy, not a
/// proven silicon fact: SGI RDP Command Summary Table 10 requires the
/// starting destination tile's `tmem` field to already name a high-half
/// word (`>= 256`, enforced by `decode_load_tlut`'s pre-existing gate
/// before this arm runs, and retained unchanged here) and describes the
/// quadrication stride; libultra `gbi.h`'s `gDPLoadTLUTCmd` is cited
/// elsewhere only for the command's wire shape (field layout), not as
/// authority for either the high-half requirement or overflow behavior.
/// Neither source defines what happens once `base + entry` advances past
/// word 511. Real-hardware measurement of that overflow behavior remains
/// the frontier this function does not close.
const fn project_tlut_full_domain_word(base_word: u16, entry_index: u64) -> u16 {
    ((base_word as u64 + entry_index) & 0x01ff) as u16
}

/// One four-byte fragment slot of a split-bank (32-bit) load: a nine-bit
/// index into each 2 KiB TMEM half.
///
/// A 64-bit source word carries two 32-bit texels and lands in ONE slot of
/// each half -- both texels' red/green bytes in the low half, their
/// blue/alpha bytes at the same offset in the high half -- so consecutive
/// source words fill consecutive slots, two slots per 64-bit TMEM word. The
/// RGBA32 reader (`tmem/read.rs::rgba32_low_address`) addresses texels at
/// two bytes per texel per half, which is this packing.
///
/// Hardware model, two independent MIT sources that agree:
/// - paraLLEl-RDP `shaders/tmem_update.comp` `update_tmem_32` (pinned
///   388d70f, lines 108-317) runs per 16-bit slot of a half
///   (`tmem16_index & 0x3ff`). LoadBlock takes `word_offset = pixel_offset >>
///   1` (two texels per source word), and with `vram_size == 3` reads
///   `rdram_addr = line + 4 * upload_x`, so slot `k` of each half holds texel
///   `k`: the high 16 bits (R,G) go to the low half and the low 16 bits (B,A)
///   to the high half. The odd-row exchange is `upload_x ^= (t & 1) << 1` in
///   16-bit slots, i.e. this type's slot index `^ 1`. LoadTile strides rows
///   by `tmem_stride_words = line * 4` 16-bit slots, i.e. `line * 2` slots
///   here, with the same `(upload_y & 1) << 1` exchange.
/// - RT64 `src/hle/rt64_rdp.cpp` `loadToTMEMCommon<RGBA32 = true>` (pinned
///   oracle f0728a25, lines 400-425) advances the TMEM address by
///   `tmemAdvance = 0x4` per source word under `RDP_TMEM_MASK16`, against
///   `0x8` for every other load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SplitBankSlot(u16);

impl SplitBankSlot {
    const SLOTS_PER_HALF: u64 = 512;
    const SLOT_BYTES: u32 = 4;
    const HIGH_HALF_BASE: u32 = 2048;

    /// `relative` is the slot's offset from the tile base before the wrap
    /// ([`relative_destination`]); `row` is the tile-relative row that
    /// selects the odd-row exchange.
    fn project(base: TmemWordAddress, row: u64, relative: u64) -> Result<Self, &'static str> {
        let slot = u64::from(base.get())
            .checked_mul(2)
            .and_then(|base| base.checked_add(relative))
            .ok_or("split-bank TMEM slot overflows")?;
        let exchanged = slot ^ (row & 1);
        Ok(Self((exchanged % Self::SLOTS_PER_HALF) as u16))
    }

    /// The low-half 64-bit TMEM word that holds this slot.
    const fn containing_word(self) -> u16 {
        self.0 >> 1
    }

    fn physical(self) -> Result<TmemTransferPhysicalWord, &'static str> {
        let low = u32::from(self.0) * Self::SLOT_BYTES;
        let high = low + Self::HIGH_HALF_BASE;
        Ok(TmemTransferPhysicalWord::SplitBanks {
            low: TmemRange::try_new(low, low + Self::SLOT_BYTES)
                .map_err(|_| "low split-bank TMEM fragment is outside TMEM")?,
            high: TmemRange::try_new(high, high + Self::SLOT_BYTES)
                .map_err(|_| "high split-bank TMEM fragment is outside TMEM")?,
        })
    }
}

/// Where one Block/Tile source word lands before layout projection: its
/// tile-relative row (the DXT accumulator for LoadBlock) and its source-word
/// column counted from the projection's column origin.
struct TransferCursor {
    row: u64,
    column_word: u64,
}

/// TMEM holds 512 destination units of either layout: 64-bit words, or
/// four-byte slots per split-bank half.
const TMEM_DESTINATION_UNITS: u64 = 512;

/// A Block/Tile word's destination relative to the tile base, in its
/// layout's destination units, before the TMEM wrap and the odd-row
/// exchange: the column (halved for the mirrored layout, whose two source
/// words share one row word) plus the row times the line stride (`line`
/// words, or `line * 2` split-bank slots).
fn relative_destination(
    layout: TmemTransferLayout,
    line_words: u16,
    cursor: &TransferCursor,
) -> Result<u64, &'static str> {
    let (column, stride) = match layout {
        TmemTransferLayout::Linear64 => (cursor.column_word, u64::from(line_words)),
        TmemTransferLayout::MirroredLinear64 => (cursor.column_word >> 1, u64::from(line_words)),
        TmemTransferLayout::SplitBanks64 => (cursor.column_word, u64::from(line_words) * 2),
    };
    cursor
        .row
        .checked_mul(stride)
        .and_then(|rows| rows.checked_add(column))
        .ok_or("TMEM transfer destination overflows")
}

/// The LoadBlock transfer words that land: the prefix whose destination,
/// relative to the tile base, stays below 512 units.
///
/// paraLLEl-RDP (pinned 388d70f) gathers each TMEM unit from the source
/// word `X` that solves `X + t(X) * stride == word_offset`, where the
/// tile-relative `word_offset` is below 512 (`tmem_update.comp`
/// `update_tmem_16` lines 321-373 and `update_tmem_32` lines 110-193; the
/// strides come from `rdp_renderer.cpp` lines 3278, 3353 and 3393). A word
/// whose relative destination reaches 512 never lands: it does not wrap
/// onto the units of earlier words. That destination never decreases with
/// `X`, so the landed words are a prefix of the transfer.
pub(crate) fn landed_block_words(
    layout: TmemTransferLayout,
    line_words: u16,
    dxt: TmemDxt,
    requested: TmemTransferWordCount,
) -> Result<TmemTransferWordCount, &'static str> {
    for word in requested.indices() {
        let column_word = u64::from(word.get());
        let cursor = TransferCursor {
            row: (column_word * u64::from(dxt.get())) >> 11,
            column_word,
        };
        if relative_destination(layout, line_words, &cursor)? >= TMEM_DESTINATION_UNITS {
            return Ok(TmemTransferWordCount::new(word.get()));
        }
    }
    Ok(requested)
}

/// Source RDRAM byte stride between consecutive LoadTLUT transfer words.
///
/// paraLLEl-RDP `rdp_renderer.cpp` + `shaders/tmem_update.comp` (`update_tmem_lut`):
/// 16-bit `SetTextureImage` steps one 2-byte texel per iteration, whereas 8-bit
/// (8 texels/burst) and 32-bit (2 texels/burst) step one 8-byte RDRAM burst per
/// iteration and replicate the first 16-bit halfword of each burst.
pub(crate) const fn tlut_source_stride(image_size: PixelSize) -> u32 {
    match image_size {
        PixelSize::Bits16 => 2,
        PixelSize::Bits8 | PixelSize::Bits32 => 8,
        PixelSize::Bits4 => 0,
    }
}

pub(crate) fn project_tmem_transfer_word(
    descriptor: TileDescriptor,
    image_size: PixelSize,
    kind: TmemLoadKind,
    layout: TmemTransferLayout,
    transfer_words: TmemTransferWordCount,
    words_per_row: u16,
    word: TmemTransferWordIndex,
) -> Result<TmemTransferGeometry, &'static str> {
    if !transfer_words.contains(word) {
        return Err("TMEM transfer word index is outside the declared plan");
    }
    let word = u64::from(word.get());
    let cursor = match kind {
        TmemLoadKind::Block { dxt, .. } => {
            // **The exchange bit is the TILE-RELATIVE row, with no T-origin
            // term.** See `odd_row_exchange`'s doc in `tmem/read.rs` for the
            // full derivation; the short form is that LoadBlock's DXT
            // accumulator starts at zero for every load whatever `tl` is, so
            // the row parity is `(word * dxt) >> 11` alone (paraLLEl-RDP
            // `update_tmem_16`/`update_tmem_32`: `(word_offset * dxt) >> 16`
            // on a `dxt << 5` accumulator; RT64 `loadToTMEMCommon`'s
            // `dxtCounter` starts at `0x0`).
            //
            // This previously read `(source_t.raw() + advance) & 1`. The
            // `source_t` term is not on hardware, and it did not cancel
            // against anything: the READER derives its own parity from the
            // tile's `low_t` (a different field, and `.integer()` = `raw >> 2`
            // rather than `.raw()`, so a different unit). Enumerated over
            // `low_t` x `source_t` x `row`, writer and reader disagreed in 256
            // of 512 cases, and on a disagreeing row every texel was fetched
            // from the wrong 4-byte half of its 64-bit word -- wrong colour at
            // correct coordinates, which is the "noise, not imagery" signature
            // in `docs/rt64/RT64-WM2000-TEXTURE-STATE.md`.
            let row = word
                .checked_mul(u64::from(dxt.get()))
                .ok_or("TMEM LoadBlock DXT product overflows")?
                >> 11;
            TransferCursor {
                row,
                column_word: word,
            }
        }
        TmemLoadKind::Tile { .. } => {
            if words_per_row == 0 {
                return Err("TMEM LoadTile row word count is zero");
            }
            // Same rule as the Block arm above: the exchange bit is the
            // tile-relative row alone.
            //
            // This arm's previous `(low_t.integer() + row) & 1` was harmless
            // in isolation -- the reader carried the identical term, so the
            // two cancelled and LoadTile texels came back correct -- but it
            // placed every odd-origin tile's bytes at non-hardware addresses,
            // and it is the term whose LoadBlock counterpart did NOT cancel.
            // Removing it from both sides makes the layout hardware's own.
            TransferCursor {
                row: word / u64::from(words_per_row),
                column_word: word % u64::from(words_per_row),
            }
        }
        TmemLoadKind::Tlut { .. } => {
            // Hardware LoadTLUT TMEM addressing (paraLLEl-RDP `shaders/tmem_update.comp`
            // `update_tmem_lut` + real-silicon `LoadTLUT_*` tests):
            // - Linear tiles (`4b`/`8b`/`16b`): word advance is `2^(t - v + 2)` words per
            //   iteration (or `word >> 1` mirrored writes for `(32b image, 4b tile)` where
            //   `t - v + 2 == -1`), wrapping across the full 512-word TMEM domain (`& 0x1ff`).
            //   The canonical `gDPLoadTLUT_*` macro uses `(16b image, 4b tile)` (`diff = 0`),
            //   which yields consecutive 1-word stride `base + word`.
            // - Split-bank 32-bit tiles (`Bits32`): same word stride as `Bits16`
            //   (`2^(4 - v)` words per iteration), writing the replicated 32-bit slot
            //   `[hi, lo, hi, lo]` into bytes `0..4` of `((base + offset) & 0xff)` in both
            //   low and high TMEM halves.
            let v: i32 = match image_size {
                PixelSize::Bits8 => 1,
                PixelSize::Bits16 => 2,
                PixelSize::Bits32 => 3,
                PixelSize::Bits4 => return Err("direct 4-bit SetTextureImage is unsupported for LoadTLUT"),
            };
            let t: i32 = match descriptor.size() {
                PixelSize::Bits4 => 0,
                PixelSize::Bits8 => 1,
                PixelSize::Bits16 => 2,
                PixelSize::Bits32 => 3,
            };
            let row_advance =
                u16::try_from(word).map_err(|_| "TMEM transfer row advance exceeds u16")?;
            if t == 3 {
                let shift = (4 - v) as u32;
                let word_offset = word << shift;
                let low_word = ((u64::from(descriptor.tmem().get()) + word_offset) & 0x00ff) as u16;
                let low_start = u32::from(low_word) * 8;
                let high_start = low_start + SplitBankSlot::HIGH_HALF_BASE;
                return Ok(TmemTransferGeometry {
                    destination_word: low_word,
                    row_advance,
                    odd_row_exchange: false,
                    physical: TmemTransferPhysicalWord::SplitBanks {
                        low: TmemRange::try_new(low_start, low_start + 4)
                            .map_err(|_| "low split-bank LoadTLUT fragment is outside TMEM")?,
                        high: TmemRange::try_new(high_start, high_start + 4)
                            .map_err(|_| "high split-bank LoadTLUT fragment is outside TMEM")?,
                    },
                });
            }
            let diff = t - v + 2;
            let word_offset = if diff < 0 {
                word >> ((-diff) as u32)
            } else {
                word << (diff as u32)
            };
            let destination_word =
                project_tlut_full_domain_word(descriptor.tmem().get(), word_offset);
            return Ok(TmemTransferGeometry {
                destination_word,
                row_advance,
                odd_row_exchange: false,
                physical: TmemTransferPhysicalWord::Linear(
                    TmemRange::try_new(
                        u32::from(destination_word) * 8,
                        u32::from(destination_word) * 8 + 8,
                    )
                    .map_err(|_| "linear TMEM transfer word is outside TMEM")?,
                ),
            });
        }
    };
    let row_advance =
        u16::try_from(cursor.row).map_err(|_| "TMEM transfer row advance exceeds u16")?;
    let odd_row_exchange = cursor.row & 1 != 0;
    let relative = relative_destination(layout, descriptor.line_words(), &cursor)?;
    let (destination_word, physical) = match layout {
        TmemTransferLayout::Linear64 | TmemTransferLayout::MirroredLinear64 => {
            let destination = u64::from(descriptor.tmem().get())
                .checked_add(relative)
                .ok_or("TMEM transfer destination word overflows")?;
            let destination = (destination & 0x01ff) as u16;
            let start = u32::from(destination) * 8;
            (
                destination,
                TmemTransferPhysicalWord::Linear(
                    TmemRange::try_new(start, start + 8)
                        .map_err(|_| "linear TMEM transfer word is outside TMEM")?,
                ),
            )
        }
        TmemTransferLayout::SplitBanks64 => {
            let slot = SplitBankSlot::project(descriptor.tmem(), cursor.row, relative)?;
            (slot.containing_word(), slot.physical()?)
        }
    };
    Ok(TmemTransferGeometry {
        destination_word,
        row_advance,
        odd_row_exchange,
        physical,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemTransferPlan {
    source: TmemLoadSourcePlan,
    destination: TmemLoadDestinationPlan,
    logical_source_bytes: u32,
    transfer_words: TmemTransferWordCount,
    undefined_padding_bytes: u32,
    words_per_row: u16,
    row_count: u16,
    layout: TmemTransferLayout,
    kind: TmemLoadKind,
    epoch: TmemLoadEpoch,
    tile: TileIndex,
    source_image: TextureImage,
    tile_descriptor: TileDescriptor,
}

impl TmemTransferPlan {
    #[allow(clippy::too_many_arguments)]
    pub(crate) const fn new(
        source: TmemLoadSourcePlan,
        destination: TmemLoadDestinationPlan,
        logical_source_bytes: u32,
        transfer_words: TmemTransferWordCount,
        undefined_padding_bytes: u32,
        words_per_row: u16,
        row_count: u16,
        layout: TmemTransferLayout,
        kind: TmemLoadKind,
        epoch: TmemLoadEpoch,
        tile: TileIndex,
        source_image: TextureImage,
        tile_descriptor: TileDescriptor,
    ) -> Self {
        Self {
            source,
            destination,
            logical_source_bytes,
            transfer_words,
            undefined_padding_bytes,
            words_per_row,
            row_count,
            layout,
            kind,
            epoch,
            tile,
            source_image,
            tile_descriptor,
        }
    }

    pub const fn source(self) -> TmemLoadSourcePlan {
        self.source
    }

    pub const fn destination(self) -> TmemLoadDestinationPlan {
        self.destination
    }

    pub const fn logical_source_bytes(self) -> u32 {
        self.logical_source_bytes
    }

    pub const fn transfer_words(self) -> TmemTransferWordCount {
        self.transfer_words
    }

    pub const fn written_bytes(self) -> u32 {
        self.transfer_words.get() * 8
    }

    /// Bytes touched by complete 64-bit transfer words whose values are not
    /// defined by the logical source span. This is effect coverage, never a
    /// promise that padding contains zeroes or valid texture content.
    pub const fn undefined_padding_bytes(self) -> u32 {
        self.undefined_padding_bytes
    }

    pub const fn words_per_row(self) -> u16 {
        self.words_per_row
    }

    pub const fn row_count(self) -> u16 {
        self.row_count
    }

    pub const fn layout(self) -> TmemTransferLayout {
        self.layout
    }

    pub(crate) const fn kind(self) -> TmemLoadKind {
        self.kind
    }

    pub const fn epoch(self) -> TmemLoadEpoch {
        self.epoch
    }

    pub const fn tile(self) -> TileIndex {
        self.tile
    }

    pub const fn source_image(self) -> TextureImage {
        self.source_image
    }

    pub const fn tile_descriptor(self) -> TileDescriptor {
        self.tile_descriptor
    }

    pub(crate) fn geometry_for_word(self, word: TmemTransferWordIndex) -> Result<TmemTransferGeometry, &'static str> {
        project_tmem_transfer_word(
            self.tile_descriptor,
            self.source_image.size(),
            self.kind,
            self.layout,
            self.transfer_words,
            self.words_per_row,
            word,
        )
    }

    pub fn destination_word(self, word: TmemTransferWordIndex) -> Result<u16, &'static str> {
        Ok(self.geometry_for_word(word)?.destination_word())
    }

    pub fn logical_source_offset(self, word: TmemTransferWordIndex) -> Result<u32, &'static str> {
        if !self.transfer_words.contains(word) {
            return Err("TMEM transfer word index is outside the declared plan");
        }
        match self.kind {
            TmemLoadKind::Block { .. } => Ok(word.get() * 8),
            TmemLoadKind::Tile { .. } => {
                let row_bytes = self.logical_source_bytes / u32::from(self.row_count);
                let row = word.get() / u32::from(self.words_per_row);
                let within = word.get() % u32::from(self.words_per_row);
                row.checked_mul(row_bytes)
                    .and_then(|offset| offset.checked_add(within * 8))
                    .ok_or("TMEM LoadTile logical source offset overflows")
            }
            // 16-bit TLUT sources step 2 bytes/entry; 8-bit and 32-bit sources
            // step one 8-byte RDRAM burst per entry and read its first 2 bytes.
            TmemLoadKind::Tlut { .. } => Ok(word.get() * tlut_source_stride(self.source_image.size())),
        }
    }

    pub fn row_advance_for_word(self, word: TmemTransferWordIndex) -> Result<u16, &'static str> {
        Ok(self.geometry_for_word(word)?.row_advance())
    }

    pub fn physical_word(self, word: TmemTransferWordIndex) -> Result<TmemTransferPhysicalWord, &'static str> {
        Ok(self.geometry_for_word(word)?.physical())
    }

    pub fn defined_source_byte_mask(self, word: TmemTransferWordIndex) -> Result<u8, &'static str> {
        if !self.transfer_words.contains(word) {
            return Err("TMEM transfer word index is outside the declared plan");
        }
        // TLUT's mask names which of the destination word's 8 bytes are
        // *captured source* bytes (the entry's 2 real bytes at offsets 0-1,
        // per `logical_source_offset`'s `word * 2` addressing) -- not which
        // bytes hold defined destination content. The other 6 bytes are real,
        // defined TMEM content (quadricated copies, not undefined padding:
        // `undefined_padding_bytes` stays 0 for Tlut), but the hardware
        // derives them from the same 2 bytes this mask reports rather than
        // capturing them independently from the source.
        if matches!(self.kind, TmemLoadKind::Tlut { .. }) {
            return Ok(0x03);
        }
        let defined = match self.kind {
            // **Every Block/Tile word supplies all eight source bytes.**
            //
            // The DMA copies whole 64-bit words, so a row whose logical texels
            // stop mid-word still reads that word's remaining bytes from the
            // adjacent RDRAM -- the source plan declares the padded span, and
            // the executors receive eight real bytes. Verified in the pinned
            // RT64 oracle's live loader: `loadWord` is commented "Copy the
            // entire word" and loops `i < 8` (`rt64_rdp.cpp:369-397`), driven
            // `wordsPerRow` times per row (`:459-468`).
            //
            // **This was a partial count**, `logical_source_bytes` minus the
            // word's offset, which made a short tail's lanes `None`. Those
            // lanes then CLEARED destination validity (`physical.rs:656`, the
            // only such site), so a later overlapping load punched holes in an
            // already-loaded TLUT and a texrect sampling one aborted the run.
            TmemLoadKind::Block { .. } | TmemLoadKind::Tile { .. } => 8,
            TmemLoadKind::Tlut { .. } => 0,
        };
        Ok(if defined == 8 {
            u8::MAX
        } else {
            (1_u16.checked_shl(defined).unwrap_or(0) - 1) as u8
        })
    }

    /// Reports which of the destination word's 8 bytes hold defined TMEM
    /// content after this transfer -- distinct from
    /// [`defined_source_byte_mask`](Self::defined_source_byte_mask), which
    /// names captured *source* bytes. For Block/Tile the two masks are equal:
    /// every defined destination byte is copied from its own captured source
    /// byte, one-for-one. TLUT is the one kind where they diverge: only 2
    /// source bytes are captured per entry (`defined_source_byte_mask` stays
    /// `0x03`), but hardware quadricates them into all 8 destination bytes
    /// (`undefined_padding_bytes` is 0 for `Tlut`), so every lane is real,
    /// defined content.
    pub fn defined_destination_byte_mask(self, word: TmemTransferWordIndex) -> Result<u8, &'static str> {
        if !self.transfer_words.contains(word) {
            return Err("TMEM transfer word index is outside the declared plan");
        }
        if matches!(self.kind, TmemLoadKind::Tlut { .. }) {
            return Ok(0xff);
        }
        self.defined_source_byte_mask(word)
    }

    /// Returns the public odd-row exchange selector for one complete 64-bit
    /// transfer word. It follows the tile-relative row: LoadBlock's DXT
    /// accumulator starts at zero whatever TL is (paraLLEl-RDP
    /// `tmem_update.comp` 375-380, 446).
    pub fn word_uses_odd_row_exchange(self, word: TmemTransferWordIndex) -> Result<bool, &'static str> {
        Ok(self.geometry_for_word(word)?.odd_row_exchange())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
// Command-state snapshots remain pointer-free and Copy; only
// `BoundTmemTransfer` is an immutable checked plan view. Introducing shared
// heap ownership here would blur the command-state boundary before M4.2 owns
// a consuming execution capability and durable TMEM.
#[allow(clippy::large_enum_variant)]
pub enum TmemLoadContract {
    Transfer(TmemTransferPlan),
}

/// Ordinal of one 64-bit DMA word within one TMEM load's transfer.
///
/// `u32`, not `u16`: a 12-bit-wrapped LoadTile moves up to 2,048 words a row
/// (4,095 RGBA32 texels, paraLLEl-RDP `rdp_renderer.cpp` `load_tile` 3119)
/// for up to 1,024 rows, and every word is transferred even when later ones
/// overwrite earlier TMEM (`load_tile_iteration` 3406-3408).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TmemTransferWordIndex(u32);

impl TmemTransferWordIndex {
    pub const fn new(index: u32) -> Self {
        Self(index)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl core::fmt::Display for TmemTransferWordIndex {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// How many 64-bit DMA words one TMEM load transfers. See
/// [`TmemTransferWordIndex`] for why it is wider than TMEM's 512 words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemTransferWordCount(u32);

impl TmemTransferWordCount {
    pub const fn new(count: u32) -> Self {
        Self(count)
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    pub const fn contains(self, index: TmemTransferWordIndex) -> bool {
        index.0 < self.0
    }

    pub fn indices(self) -> impl Iterator<Item = TmemTransferWordIndex> {
        (0..self.0).map(TmemTransferWordIndex)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TmemTransferPhysicalWord {
    Linear(TmemRange),
    SplitBanks { low: TmemRange, high: TmemRange },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemTransferWord {
    index: TmemTransferWordIndex,
    logical_source_offset: u32,
    source_access_index: u32,
    source_access_byte_offset: u32,
    defined_source_byte_mask: u8,
    defined_destination_byte_mask: u8,
    destination_word: u16,
    row_advance: u16,
    odd_row_exchange: bool,
    physical: TmemTransferPhysicalWord,
}

impl TmemTransferWord {
    /// Mints one checked transfer word. `defined_destination_byte_mask` must
    /// be a nonzero low-bit-prefix mask (see
    /// [`TmemTransferPlan::defined_destination_byte_mask`]) whose popcount is
    /// at least `defined_source_byte_mask`'s -- a destination can never claim
    /// fewer defined bytes than the source bytes it was built from. Both
    /// masks are minted exclusively from
    /// [`TmemTransferPlan`](TmemTransferPlan)'s own
    /// `defined_source_byte_mask`/`defined_destination_byte_mask`; no caller
    /// chooses either independently.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        index: TmemTransferWordIndex,
        logical_source_offset: u32,
        source_access_index: u32,
        source_access_byte_offset: u32,
        defined_source_byte_mask: u8,
        defined_destination_byte_mask: u8,
        destination_word: u16,
        row_advance: u16,
        odd_row_exchange: bool,
        physical: TmemTransferPhysicalWord,
    ) -> Self {
        debug_assert!(
            defined_destination_byte_mask != 0
                && (defined_destination_byte_mask & defined_destination_byte_mask.wrapping_add(1))
                    == 0,
            "defined_destination_byte_mask must be a nonzero low-bit prefix"
        );
        debug_assert!(
            defined_source_byte_mask.count_ones() <= defined_destination_byte_mask.count_ones(),
            "a TMEM transfer word cannot claim fewer defined destination bytes than captured source bytes"
        );
        Self {
            index,
            logical_source_offset,
            source_access_index,
            source_access_byte_offset,
            defined_source_byte_mask,
            defined_destination_byte_mask,
            destination_word,
            row_advance,
            odd_row_exchange,
            physical,
        }
    }

    /// Test-only escape hatch that rewrites both defined-byte masks after
    /// construction, bypassing [`TmemTransferWord::new`]'s `debug_assert!`
    /// invariant checks. Exists solely so `tmem::physical`'s hostile tests can
    /// build an invariant-violating word under a debug build and assert that
    /// the release-surviving `physical_defined_lane_mask` check rejects it.
    /// Never compiled into a non-test build.
    #[cfg(test)]
    pub(crate) fn forge_masks_for_test(
        &mut self,
        defined_source_byte_mask: u8,
        defined_destination_byte_mask: u8,
    ) {
        self.defined_source_byte_mask = defined_source_byte_mask;
        self.defined_destination_byte_mask = defined_destination_byte_mask;
    }

    pub const fn index(self) -> TmemTransferWordIndex {
        self.index
    }

    pub const fn logical_source_offset(self) -> u32 {
        self.logical_source_offset
    }

    pub const fn source_access_index(self) -> u32 {
        self.source_access_index
    }

    pub const fn source_access_byte_offset(self) -> u32 {
        self.source_access_byte_offset
    }

    pub const fn defined_source_byte_mask(self) -> u8 {
        self.defined_source_byte_mask
    }

    pub const fn defined_destination_byte_mask(self) -> u8 {
        self.defined_destination_byte_mask
    }

    pub const fn destination_word(self) -> u16 {
        self.destination_word
    }

    pub const fn row_advance(self) -> u16 {
        self.row_advance
    }

    pub const fn odd_row_exchange(self) -> bool {
        self.odd_row_exchange
    }

    pub const fn physical(self) -> TmemTransferPhysicalWord {
        self.physical
    }
}

impl TmemLoadSourcePlan {
    pub(crate) const fn new(
        identity: TmemLoadSourceIdentity,
        source_access_identity: JournalIdentity,
        first_access_index: u32,
        first_operation: OperationId,
        access_count: u16,
        total_bytes: u32,
    ) -> Self {
        Self {
            identity,
            source_access_identity,
            first_access_index,
            first_operation,
            access_count,
            total_bytes,
        }
    }

    pub const fn identity(self) -> TmemLoadSourceIdentity {
        self.identity
    }

    pub const fn source_access_identity(self) -> JournalIdentity {
        self.source_access_identity
    }

    pub const fn first_access_index(self) -> u32 {
        self.first_access_index
    }

    pub const fn first_operation(self) -> OperationId {
        self.first_operation
    }

    pub const fn access_count(self) -> u16 {
        self.access_count
    }

    pub const fn total_bytes(self) -> u32 {
        self.total_bytes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TmemLoadKind {
    Block {
        source_s: TileCoordinate,
        source_t: TileCoordinate,
        high_s: TileCoordinate,
        dxt: TmemDxt,
    },
    Tile {
        bounds: TileSize,
    },
    Tlut {
        bounds: TileSize,
        entries: TlutEntryCount,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemLoad {
    epoch: TmemLoadEpoch,
    tile: TileIndex,
    source_image: TextureImage,
    tile_descriptor: TileDescriptor,
    kind: TmemLoadKind,
    contract: TmemLoadContract,
}

impl TmemLoad {
    pub(crate) const fn new(
        epoch: TmemLoadEpoch,
        tile: TileIndex,
        source_image: TextureImage,
        tile_descriptor: TileDescriptor,
        kind: TmemLoadKind,
        transfer_plan: TmemTransferPlan,
    ) -> Self {
        Self {
            epoch,
            tile,
            source_image,
            tile_descriptor,
            kind,
            contract: TmemLoadContract::Transfer(transfer_plan),
        }
    }

    pub const fn epoch(self) -> TmemLoadEpoch {
        self.epoch
    }

    pub const fn tile(self) -> TileIndex {
        self.tile
    }

    pub const fn source_image(self) -> TextureImage {
        self.source_image
    }

    pub const fn tile_descriptor(self) -> TileDescriptor {
        self.tile_descriptor
    }

    pub const fn kind(self) -> TmemLoadKind {
        self.kind
    }

    pub const fn source_plan(self) -> TmemLoadSourcePlan {
        match self.contract {
            TmemLoadContract::Transfer(plan) => plan.source(),
        }
    }

    pub const fn contract(self) -> TmemLoadContract {
        self.contract
    }

    pub const fn transfer_plan(self) -> TmemTransferPlan {
        match self.contract {
            TmemLoadContract::Transfer(plan) => plan,
        }
    }
}
