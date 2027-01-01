//! Machine format version 26 (`F26`) — the first released save-state wire format.
//!
//! Spec references:
//! - Save-Format Spec R4 §5.1–§5.4 (version 26, wire types, field dispositions, timing decoupling)
//! - Save-Format Spec R3 §5, §6, §11.2 (typed sections, wire-only validation)
//!
//! Every struct here is completely independent of live runtime structs.
//! Released modules are frozen once added to `RELEASED_FORMATS`.

use std::collections::BTreeSet;

use crate::codec::{
    BoundedAscii, BoundedBytes, BoundedVec, FixedBools, FixedBytes, SchemaWriter, WireCodec,
    WireDecodeError, WireReader, WireWriter,
};
use crate::timing::{
    resolve_timing_compatibility, TimingCompatError, TimingResolution, CURRENT_DEFAULT_CLOCK,
    CURRENT_DEFAULT_RDP_POLICY,
};
use crate::{wire_enum, wire_struct};

/// Eight-byte magic prefix for `machine.bin`.
pub const MACHINE_MAGIC: [u8; 8] = *b"FN64MACH";

/// Machine payload format number for this module.
pub const FORMAT_VERSION: u32 = 26;

/// Canonical N64 expanded RDRAM byte length (8 MiB, guest byte order).
pub const RDRAM_BYTES: usize = 8 * 1024 * 1024;
/// Maximum RDP bus address layout size (16 MiB; used by live RDP image addresses).
pub const RDP_BUS_LAYOUT_MAX_BYTES: u32 = 16 * 1024 * 1024;
/// Maximum encoded `machine.bin` payload size accepted by reader & writer (32 MiB).
pub const MAX_MACHINE_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
pub const ICACHE_LINES: usize = 512;
pub const DCACHE_LINES: usize = 512;
pub const DMEM_BYTES: usize = 4096;
pub const IMEM_BYTES: usize = 4096;
pub const TMEM_BYTES: usize = 4096;
pub const PIF_RAM_BYTES: usize = 64;
pub const PI_BUFFER_BYTES: usize = 128;
pub const FLASH_PAGE_BYTES: usize = 128;
pub const HIDDEN_COVERAGE_PAGE_SLOTS: usize = 4096;
pub const MAX_HIDDEN_COVERAGE_PAGES: u32 = 1024;
pub const MAX_DEPTH_SURFACES: u32 = 64;
pub const MAX_DEPTH_TOTAL_PIXELS: u64 = 4 * 1024 * 1024;
pub const MAX_COLOR_IMAGE_ROWS: u32 = 8;
pub const MAX_RSP_BOOT_IMAGES: u32 = 64;
pub const MAX_RSP_BOOT_IMAGE_BYTES: u32 = 4096;
pub const MAX_RSP_TASK_LINEAGES: u32 = 64;
pub const MAX_SCHEDULED_EVENTS: u32 = 8;

/// Validation error for wire-representable machine invariants (Spec R3 §11.2).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ValidationError {
    #[error("field '{field}' has invalid value {value}: {reason}")]
    Range {
        field: &'static str,
        value: u64,
        reason: &'static str,
    },
    #[error("invariant violated ({what}): {reason}")]
    Invariant {
        what: &'static str,
        reason: &'static str,
    },
}

// ---------------------------------------------------------------------------
// Section 1: Timing (Spec R4 §5.3, §5.4)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimingSection {
    /// CPU clock identifier that produced this save (e.g. `"block-v3"`).
    pub clock: BoundedAscii<64>,
    /// RDP retirement policy identifier (e.g. `"fn64.rdp-retirement.work.v3"`).
    pub rdp_policy: BoundedAscii<96>,
    /// Optional last-executed instruction word for pipeline stall timing.
    /// Cleared to `None` when adapting a released save onto a newer clock.
    pub predecessor: Option<u32>,
    /// 512 instruction-cache tag entries (timing only).
    pub icache_tags: Box<[u32; ICACHE_LINES]>,
    /// 512 data-cache tag entries (timing only).
    pub dcache_tags: Box<[u32; DCACHE_LINES]>,
}

wire_struct!(TimingSection {
    clock: BoundedAscii<64> ["ascii_id; clock_name"],
    rdp_policy: BoundedAscii<96> ["ascii_id; rdp_policy_name"],
    predecessor: Option<u32> ["unit=mips_word"],
    icache_tags: Box<[u32; ICACHE_LINES]> ["len=512; unit=cache_tag"],
    dcache_tags: Box<[u32; DCACHE_LINES]> ["len=512; unit=cache_tag"],
});

// ---------------------------------------------------------------------------
// Section 2: CPU (Spec R3 §6.1, R4 §5.3)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TlbEntry {
    pub page_mask: u32,
    pub entry_hi: u64,
    pub entry_lo0: u32,
    pub entry_lo1: u32,
}

wire_struct!(TlbEntry {
    page_mask: u32 ["mask=0x01ff_e000"],
    entry_hi: u64 ["bits=64"],
    entry_lo0: u32 ["bits=32"],
    entry_lo1: u32 ["bits=32"],
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuSection {
    /// Raw 32-bit resume PC (low word when `wide_pc` is present).
    pub pc: u32,
    /// Full 64-bit PC when parked at a `WideTransfer` boundary (R4 §5.3).
    pub wide_pc: Option<u64>,
    pub gprs: [u64; 32],
    pub hi: u64,
    pub lo: u64,
    /// 32 physical 64-bit FGRs (post-#980 FR=0 packing).
    pub physical_fgrs: [u64; 32],
    /// Composed architectural FCSR (bit 23 carries `fpu_cond` per R3 §6.1).
    pub fcsr: u32,
    /// Architectural LLbit (replaces R3's address+width per R4 §5.3).
    pub ll_bit: bool,
    pub cop0_cond: bool,
    pub cop0_status: u32,
    pub cop0_cause: u32,
    pub cop0_epc: u64,
    pub cop0_error_epc: u64,
    pub cop0_badvaddr: u64,
    pub cop0_context: u64,
    pub cop0_xcontext: u64,
    pub cop0_index: u32,
    pub cop0_entry_lo0: u32,
    pub cop0_entry_lo1: u32,
    pub cop0_page_mask: u32,
    /// Valid range 0..=31.
    pub cop0_wired: u32,
    pub cop0_entry_hi: u64,
    pub cop0_random_phase: u32,
    pub cop0_watch_lo: u32,
    pub cop0_watch_hi: u32,
    pub cop0_config: u32,
    pub cop0_tag_lo: u32,
    pub cop0_ll_addr: u32,
    pub cop0_perr: u32,
    pub cop0_write_latch: u64,
    pub cop2_latch: u64,
    pub tlb_entries: [TlbEntry; 32],
}

wire_struct!(CpuSection {
    pc: u32 ["unit=vaddr32"],
    wide_pc: Option<u64> ["unit=vaddr64"],
    gprs: [u64; 32] ["len=32; gpr0=0"],
    hi: u64,
    lo: u64,
    physical_fgrs: [u64; 32] ["len=32; post_980_fr0_packing"],
    fcsr: u32 ["bit23=fpu_cond"],
    ll_bit: bool,
    cop0_cond: bool,
    cop0_status: u32,
    cop0_cause: u32,
    cop0_epc: u64,
    cop0_error_epc: u64,
    cop0_badvaddr: u64,
    cop0_context: u64,
    cop0_xcontext: u64,
    cop0_index: u32,
    cop0_entry_lo0: u32,
    cop0_entry_lo1: u32,
    cop0_page_mask: u32,
    cop0_wired: u32 ["range=0..=31"],
    cop0_entry_hi: u64,
    cop0_random_phase: u32,
    cop0_watch_lo: u32,
    cop0_watch_hi: u32,
    cop0_config: u32,
    cop0_tag_lo: u32,
    cop0_ll_addr: u32,
    cop0_perr: u32,
    cop0_write_latch: u64,
    cop2_latch: u64,
    tlb_entries: [TlbEntry; 32] ["len=32"],
});

// ---------------------------------------------------------------------------
// Section 3: Clocks (Spec R3 §6.1)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClocksSection {
    /// Unified simulation time (`executor.sim_time == fabric.now`, Q-CLOCK).
    pub sim_time: u64,
    /// Executor authoritative CP0 Count.
    pub cp0_count: u32,
    /// Half-rate Count phase (valid range 0..=1).
    pub cp0_count_phase: u8,
    /// Executor authoritative CP0 Compare.
    pub cp0_compare: u32,
    pub cp0_timer_pending: bool,
}

wire_struct!(ClocksSection {
    sim_time: u64 ["unit=master_cycles"],
    cp0_count: u32 ["unit=half_rate_ticks"],
    cp0_count_phase: u8 ["range=0..=1"],
    cp0_compare: u32 ["unit=half_rate_ticks"],
    cp0_timer_pending: bool,
});

// ---------------------------------------------------------------------------
// Section 4: RCP (Spec R3 §6.2, R4 §5.3)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PiDomainTiming {
    pub latency: u8,
    pub pulse_width: u8,
    pub page_size: u8,
    pub release: u8,
}

wire_struct!(PiDomainTiming {
    latency: u8,
    pulse_width: u8,
    page_size: u8,
    release: u8,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AiDmaRequest {
    pub dram_addr: u32,
    pub len: u32,
    pub sample_rate_hz: u32,
}

wire_struct!(AiDmaRequest {
    dram_addr: u32 ["unit=rdram_offset"],
    len: u32 ["unit=bytes"],
    sample_rate_hz: u32 ["unit=hz"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingAi {
    /// Remaining cycles when AI paused mid-buffer (R4 §5.3).
    pub paused_remaining: Option<u32>,
    pub id: u64,
    pub token: u64,
    pub request: AiDmaRequest,
    pub started_at: u64,
    pub deadline: u64,
}

wire_struct!(PendingAi {
    paused_remaining: Option<u32> ["unit=master_cycles"],
    id: u64,
    token: u64,
    request: AiDmaRequest,
    started_at: u64 ["unit=master_cycles"],
    deadline: u64 ["unit=master_cycles"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueuedAi {
    pub id: u64,
    pub request: AiDmaRequest,
}

wire_struct!(QueuedAi {
    id: u64,
    request: AiDmaRequest,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TvType {
    Pal,
    Ntsc,
    Mpal,
}

wire_enum!(TvType {
    0 => Pal,
    1 => Ntsc,
    2 => Mpal,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdramChip {
    pub device_type: u32,
    pub device_id_reg: u32,
    pub device_id: u16,
    pub delay: u32,
    pub mode: u32,
    pub refresh_interval: u32,
    pub refresh_row: u32,
    pub ras_interval: u32,
    pub min_interval: u32,
    pub address_select: u32,
    pub device_manufacturer: u32,
    pub row: u32,
}

wire_struct!(RdramChip {
    device_type: u32,
    device_id_reg: u32,
    device_id: u16,
    delay: u32,
    mode: u32,
    refresh_interval: u32,
    refresh_row: u32,
    ras_interval: u32,
    min_interval: u32,
    address_select: u32,
    device_manufacturer: u32,
    row: u32,
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticRegisters {
    pub ibist: u32,
    pub tbist: u32,
    pub span_test: bool,
    pub span_addr: u8,
    pub spans: Box<[u32; 128]>,
    pub line_addr: u8,
    pub lines: Box<[u32; 128]>,
}

impl Default for DiagnosticRegisters {
    fn default() -> Self {
        Self {
            ibist: 0,
            tbist: 0,
            span_test: false,
            span_addr: 0,
            spans: Box::new([0; 128]),
            line_addr: 0,
            lines: Box::new([0; 128]),
        }
    }
}

wire_struct!(DiagnosticRegisters {
    ibist: u32,
    tbist: u32,
    span_test: bool,
    span_addr: u8,
    spans: Box<[u32; 128]> ["len=128"],
    line_addr: u8,
    lines: Box<[u32; 128]> ["len=128"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpDmaReadback {
    pub mem_addr: u16,
    pub dram_addr: u32,
    pub length: u32,
}

wire_struct!(SpDmaReadback {
    mem_addr: u16 ["mask=0x1fff"],
    dram_addr: u32 ["unit=rdram_offset"],
    length: u32,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DpcRegisters {
    pub start: u32,
    pub end: u32,
    pub current: u32,
    pub status: u32,
    /// 24-bit counter (0..=0x00ff_ffff).
    pub clock: u32,
    /// 24-bit counter (0..=0x00ff_ffff).
    pub busy: u32,
    /// 24-bit counter (0..=0x00ff_ffff).
    pub pipe_busy: u32,
    /// 24-bit counter (0..=0x00ff_ffff).
    pub tmem_busy: u32,
}

wire_struct!(DpcRegisters {
    start: u32,
    end: u32,
    current: u32,
    status: u32,
    clock: u32 ["range=0..=0x00ff_ffff; width=24bit"],
    busy: u32 ["range=0..=0x00ff_ffff; width=24bit"],
    pipe_busy: u32 ["range=0..=0x00ff_ffff; width=24bit"],
    tmem_busy: u32 ["range=0..=0x00ff_ffff; width=24bit"],
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcpSection {
    // PI
    pub pi_dram_addr: u32,
    pub pi_cart_addr: u32,
    pub pi_status: u32,
    pub pi_domain1: PiDomainTiming,
    pub pi_domain2: PiDomainTiming,
    pub pi_buffer: FixedBytes<PI_BUFFER_BYTES>,
    pub pi_bus_latch: u32,
    // MI
    pub mi_pending: u32,
    pub mi_mask: u32,
    // AI
    pub ai_dram_addr: u32,
    pub ai_control: u32,
    pub ai_dacrate: u32,
    pub ai_bitrate: u32,
    pub ai_dma_address_carry: bool,
    pub current_ai: Option<PendingAi>,
    pub queued_ai: Option<QueuedAi>,
    // VI
    pub vi_registers: [u32; 14],
    pub tv_type: Option<TvType>,
    pub vi_field_interval: Option<u64>,
    pub vi_epoch: u64,
    // SI + PIF
    pub si_dram_addr: u32,
    pub si_word_addr: u16,
    pub si_word_data: u32,
    pub si_dma_error: bool,
    pub pif_ram: [u8; PIF_RAM_BYTES],
    pub joybus_frame_configured: bool,
    // RDRAM chips + diagnostic memories
    pub rdram_chips: [RdramChip; 4],
    pub diagnostics: DiagnosticRegisters,
    // SP memory + registers
    pub dmem: FixedBytes<DMEM_BYTES>,
    pub imem: FixedBytes<IMEM_BYTES>,
    pub sp_mem_addr: u16,
    pub sp_dram_addr: u32,
    pub sp_dma_readback: SpDmaReadback,
    pub sp_status: u32,
    pub sp_pc: u32,
    pub sp_semaphore: bool,
    // DPC registers
    pub dpc: DpcRegisters,
}

wire_struct!(RcpSection {
    pi_dram_addr: u32 ["unit=rdram_offset"],
    pi_cart_addr: u32,
    pi_status: u32,
    pi_domain1: PiDomainTiming,
    pi_domain2: PiDomainTiming,
    pi_buffer: FixedBytes<PI_BUFFER_BYTES> ["len=128"],
    pi_bus_latch: u32,
    mi_pending: u32,
    mi_mask: u32,
    ai_dram_addr: u32 ["unit=rdram_offset"],
    ai_control: u32,
    ai_dacrate: u32,
    ai_bitrate: u32,
    ai_dma_address_carry: bool,
    current_ai: Option<PendingAi>,
    queued_ai: Option<QueuedAi>,
    vi_registers: [u32; 14] ["len=14"],
    tv_type: Option<TvType>,
    vi_field_interval: Option<u64> ["unit=master_cycles"],
    vi_epoch: u64 ["unit=master_cycles"],
    si_dram_addr: u32 ["unit=rdram_offset"],
    si_word_addr: u16,
    si_word_data: u32,
    si_dma_error: bool,
    pif_ram: [u8; PIF_RAM_BYTES] ["len=64"],
    joybus_frame_configured: bool,
    rdram_chips: [RdramChip; 4] ["len=4"],
    diagnostics: DiagnosticRegisters,
    dmem: FixedBytes<DMEM_BYTES> ["len=4096; device_order"],
    imem: FixedBytes<IMEM_BYTES> ["len=4096; device_order"],
    sp_mem_addr: u16 ["mask=0x1fff"],
    sp_dram_addr: u32 ["unit=rdram_offset"],
    sp_dma_readback: SpDmaReadback,
    sp_status: u32,
    sp_pc: u32 ["mask=0x0fff"],
    sp_semaphore: bool,
    dpc: DpcRegisters,
});

// ---------------------------------------------------------------------------
// Section 5: RSP (Spec R3 §6.3)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VuState {
    /// 32 vector registers, 8 lanes of signed 16-bit elements each.
    pub regs: [[i16; 8]; 32],
    pub acc_hi_mid: [i32; 8],
    pub acc_lo: [u16; 8],
    pub vco: u16,
    pub vcc: u16,
    pub vce: u8,
    pub div_in: u16,
    pub div_in_loaded: bool,
    pub div_out: u16,
}

wire_struct!(VuState {
    regs: [[i16; 8]; 32] ["len=32x8"],
    acc_hi_mid: [i32; 8] ["len=8"],
    acc_lo: [u16; 8] ["len=8"],
    vco: u16,
    vcc: u16,
    vce: u8,
    div_in: u16,
    div_in_loaded: bool,
    div_out: u16,
});

/// Kept RSP register image (excluding `resume_address`, `resume_delay`,
/// and excluded DPC submission history per Q-SP).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RspRegisters {
    pub gprs: [u32; 32],
    pub dma_dram_address: u32,
    pub dma_mem_address: u32,
    pub dma_current_dram_address: u32,
    pub dma_current_mem_address: u32,
    pub dma_current_length: u32,
    pub jump_target: u32,
    pub vu: VuState,
}

wire_struct!(RspRegisters {
    gprs: [u32; 32] ["len=32"],
    dma_dram_address: u32,
    dma_mem_address: u32,
    dma_current_dram_address: u32,
    dma_current_mem_address: u32,
    dma_current_length: u32,
    jump_target: u32,
    vu: VuState,
});

/// Legal RSP interpreter states at a quiet capture cut (R3 §6.3).
/// `HleCompatibilityUnavailable` and `InFlight` are unrepresentable by design.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RspInterpreter {
    #[default]
    Reset,
    Exact {
        registers: Box<RspRegisters>,
    },
    HleCompatibility {
        registers: Box<RspRegisters>,
    },
}

wire_enum!(RspInterpreter {
    0 => Reset,
    1 => Exact { registers: Box<RspRegisters> },
    2 => HleCompatibility { registers: Box<RspRegisters> },
});

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RspSection {
    pub interpreter: RspInterpreter,
}

wire_struct!(RspSection {
    interpreter: RspInterpreter,
});

// ---------------------------------------------------------------------------
// Section 6: RDP (Spec R3 §6.4, R4 §5.3)
// ---------------------------------------------------------------------------

/// Raw 3-bit RDP image format field (0..=7, including reserved tags 5..=7 per R3 §8.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageFormat {
    #[default]
    Rgba,
    Yuv,
    ColorIndex,
    IntensityAlpha,
    Intensity,
    Reserved5,
    Reserved6,
    Reserved7,
}

wire_enum!(ImageFormat {
    0 => Rgba,
    1 => Yuv,
    2 => ColorIndex,
    3 => IntensityAlpha,
    4 => Intensity,
    5 => Reserved5,
    6 => Reserved6,
    7 => Reserved7,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PixelSize {
    #[default]
    Bits4,
    Bits8,
    Bits16,
    Bits32,
}

wire_enum!(PixelSize {
    0 => Bits4,
    1 => Bits8,
    2 => Bits16,
    3 => Bits32,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicalAddress {
    pub layout_bytes: u32,
    pub address: u32,
}

wire_struct!(PhysicalAddress {
    layout_bytes: u32 ["unit=bytes; nonzero"],
    address: u32 ["range=0..layout_bytes"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColorImage {
    pub format: ImageFormat,
    pub size: PixelSize,
    pub width: u32,
    pub address: PhysicalAddress,
}

wire_struct!(ColorImage {
    format: ImageFormat,
    size: PixelSize,
    width: u32 ["unit=pixels"],
    address: PhysicalAddress,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZImage {
    pub address: PhysicalAddress,
}

wire_struct!(ZImage {
    address: PhysicalAddress,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextureImage {
    pub format: ImageFormat,
    pub size: PixelSize,
    pub width: u16,
    pub address: PhysicalAddress,
    pub packet_layout_bytes: u32,
}

wire_struct!(TextureImage {
    format: ImageFormat,
    size: PixelSize,
    width: u16 ["unit=texels"],
    address: PhysicalAddress,
    packet_layout_bytes: u32 ["unit=bytes; nonzero"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileAddressMode {
    pub mirror: bool,
    pub clamp: bool,
}

wire_struct!(TileAddressMode {
    mirror: bool,
    clamp: bool,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileDescriptor {
    pub format: ImageFormat,
    pub size: PixelSize,
    pub line_words: u16,
    /// 9-bit TMEM word address (0..=511).
    pub tmem_word: u16,
    pub palette: u8,
    pub t: TileAddressMode,
    pub mask_t: u8,
    pub shift_t: u8,
    pub s: TileAddressMode,
    pub mask_s: u8,
    pub shift_s: u8,
}

wire_struct!(TileDescriptor {
    format: ImageFormat,
    size: PixelSize,
    line_words: u16,
    tmem_word: u16 ["range=0..=511"],
    palette: u8 ["range=0..=15"],
    t: TileAddressMode,
    mask_t: u8 ["range=0..=15"],
    shift_t: u8 ["range=0..=15"],
    s: TileAddressMode,
    mask_s: u8 ["range=0..=15"],
    shift_s: u8 ["range=0..=15"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileSize {
    /// 12-bit fixed-point quarter-texel coordinates (0..=4095).
    pub low_s: u16,
    pub low_t: u16,
    pub high_s: u16,
    pub high_t: u16,
}

wire_struct!(TileSize {
    low_s: u16 ["range=0..=4095; unit=quarter_texels"],
    low_t: u16 ["range=0..=4095; unit=quarter_texels"],
    high_s: u16 ["range=0..=4095; unit=quarter_texels"],
    high_t: u16 ["range=0..=4095; unit=quarter_texels"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileKeptState {
    pub descriptor: Option<TileDescriptor>,
    pub size: Option<TileSize>,
}

wire_struct!(TileKeptState {
    descriptor: Option<TileDescriptor>,
    size: Option<TileSize>,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetConvertState {
    pub k0: u16,
    pub k1: u16,
    pub k2: u16,
    pub k3: u16,
    pub k4: u16,
    pub k5: u16,
}

wire_struct!(SetConvertState {
    k0: u16,
    k1: u16,
    k2: u16,
    k3: u16,
    k4: u16,
    k5: u16,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetKeyRState {
    pub width_r: u16,
    pub center_r: u8,
    pub scale_r: u8,
}

wire_struct!(SetKeyRState {
    width_r: u16,
    center_r: u8,
    scale_r: u8,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetKeyGbState {
    pub width_g: u16,
    pub width_b: u16,
    pub center_g: u8,
    pub scale_g: u8,
    pub center_b: u8,
    pub scale_b: u8,
}

wire_struct!(SetKeyGbState {
    width_g: u16,
    width_b: u16,
    center_g: u8,
    scale_g: u8,
    center_b: u8,
    scale_b: u8,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrimColor {
    pub lod_frac: u8,
    pub lod_min: u8,
    pub color: u32,
}

wire_struct!(PrimColor {
    lod_frac: u8,
    lod_min: u8,
    color: u32,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrimDepth {
    pub z: u16,
    pub dz: u16,
}

wire_struct!(PrimDepth {
    z: u16,
    dz: u16,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdpScissorRect {
    pub upper_left_x: u16,
    pub upper_left_y: u16,
    pub lower_right_x: u16,
    pub lower_right_y: u16,
    pub mode: u8,
}

wire_struct!(RdpScissorRect {
    upper_left_x: u16 ["unit=quarter_pixels"],
    upper_left_y: u16 ["unit=quarter_pixels"],
    lower_right_x: u16 ["unit=quarter_pixels"],
    lower_right_y: u16 ["unit=quarter_pixels"],
    mode: u8 ["range=0..=3"],
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdpRendererState {
    pub other_mode_high: u32,
    pub other_mode_low: u32,
    pub color_image: Option<ColorImage>,
    pub z_image: Option<ZImage>,
    pub fill_color: Option<u32>,
    pub env_color: u32,
    pub prim_color: PrimColor,
    pub blend_color: u32,
    pub fog_color: u32,
    pub convert: Option<SetConvertState>,
    pub key_r: Option<SetKeyRState>,
    pub key_gb: Option<SetKeyGbState>,
    pub prim_depth: Option<PrimDepth>,
    pub combine_low: u32,
    pub combine_high: u32,
    pub scissor: Option<RdpScissorRect>,
    pub texture_image: Option<TextureImage>,
    pub tiles: [TileKeptState; 8],
    pub tmem_bytes: FixedBytes<TMEM_BYTES>,
}

wire_struct!(RdpRendererState {
    other_mode_high: u32,
    other_mode_low: u32,
    color_image: Option<ColorImage>,
    z_image: Option<ZImage>,
    fill_color: Option<u32>,
    env_color: u32,
    prim_color: PrimColor,
    blend_color: u32,
    fog_color: u32,
    convert: Option<SetConvertState>,
    key_r: Option<SetKeyRState>,
    key_gb: Option<SetKeyGbState>,
    prim_depth: Option<PrimDepth>,
    combine_low: u32,
    combine_high: u32,
    scissor: Option<RdpScissorRect>,
    texture_image: Option<TextureImage>,
    tiles: [TileKeptState; 8] ["len=8"],
    tmem_bytes: FixedBytes<TMEM_BYTES> ["len=4096"],
});

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RdpSection {
    /// RDP work walker latched drawing words: `[other_modes, scissor, color_image, texture_image]`.
    pub work_drawing: [Option<[u32; 2]>; 4],
    /// Whether a renderer was attached to the session (independent of `hidden.memory_present`).
    pub renderer_present: bool,
    pub renderer: Option<Box<RdpRendererState>>,
}

wire_struct!(RdpSection {
    work_drawing: [Option<[u32; 2]>; 4] ["len=4; order=other_modes,scissor,color_image,texture_image"],
    renderer_present: bool,
    renderer: Option<Box<RdpRendererState>>,
});

// ---------------------------------------------------------------------------
// Section 7: Cartridge (Spec R3 §6.2, R4 §5.5)
// ---------------------------------------------------------------------------

/// Typed cartridge save chip identity. Raw chip bytes sit outside `machine.bin`
/// in `media/cart.{eep,sra,fla}` per R4 §5.5.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CartridgeChipKind {
    #[default]
    None,
    Eeprom4k,
    Eeprom16k,
    Sram256k,
    Flash1m,
}

impl CartridgeChipKind {
    pub const fn expected_media_size(self) -> Option<usize> {
        match self {
            Self::None => None,
            Self::Eeprom4k => Some(512),
            Self::Eeprom16k => Some(2048),
            Self::Sram256k => Some(32 * 1024),
            Self::Flash1m => Some(128 * 1024),
        }
    }

    pub const fn canonical_media_name(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Eeprom4k | Self::Eeprom16k => Some("media/cart.eep"),
            Self::Sram256k => Some("media/cart.sra"),
            Self::Flash1m => Some("media/cart.fla"),
        }
    }
}

wire_enum!(CartridgeChipKind {
    0 => None,
    1 => Eeprom4k,
    2 => Eeprom16k,
    3 => Sram256k,
    4 => Flash1m,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlashMode {
    #[default]
    ReadArray,
    Status,
    SiliconId,
    LoadBytePage,
}

wire_enum!(FlashMode {
    0 => ReadArray,
    1 => Status,
    2 => SiliconId,
    3 => LoadBytePage,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlashEraseSetup {
    #[default]
    None,
    Chip,
    Sector {
        sector: u8,
    },
}

wire_enum!(FlashEraseSetup {
    0 => None,
    1 => Chip,
    2 => Sector { sector: u8 },
});

/// Kept FlashRAM register state (excluding `pending` per Q-SAVE; `initialized` is residual).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlashRegisters {
    pub write_buffer: Option<FixedBytes<FLASH_PAGE_BYTES>>,
    pub erase_complete: bool,
    pub status: u8,
    pub flash_type: u32,
    pub flash_maker: u32,
    pub mode: FlashMode,
    pub erase_setup: FlashEraseSetup,
}

impl Default for FlashRegisters {
    fn default() -> Self {
        Self {
            write_buffer: None,
            erase_complete: false,
            status: 0x80 | 0x08 | 0x04,
            flash_type: 0x1111_8001,
            flash_maker: 0x00C2_001E,
            mode: FlashMode::ReadArray,
            erase_setup: FlashEraseSetup::None,
        }
    }
}

wire_struct!(FlashRegisters {
    write_buffer: Option<FixedBytes<FLASH_PAGE_BYTES>> ["len=128"],
    erase_complete: bool,
    status: u8,
    flash_type: u32,
    flash_maker: u32,
    mode: FlashMode,
    erase_setup: FlashEraseSetup,
});

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CartSection {
    pub chip_kind: CartridgeChipKind,
    pub flash: FlashRegisters,
}

wire_struct!(CartSection {
    chip_kind: CartridgeChipKind,
    flash: FlashRegisters,
});

// ---------------------------------------------------------------------------
// Section 8: Ports (Spec R3 §6.1, R4 §5.3)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PortState {
    #[default]
    StandardControllerNoPak,
    StandardControllerControllerPak,
    StandardControllerRumblePak,
    Absent,
}

wire_enum!(PortState {
    0 => StandardControllerNoPak,
    1 => StandardControllerControllerPak,
    2 => StandardControllerRumblePak,
    3 => Absent,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapAccessory {
    ControllerPak,
    RumblePak,
}

wire_enum!(SwapAccessory {
    0 => ControllerPak,
    1 => RumblePak,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AccessoryLink {
    #[default]
    Wired,
    Removed {
        insert: SwapAccessory,
        since: u64,
    },
    Unidentified,
    Identified {
        motor_ready: bool,
    },
}

wire_enum!(AccessoryLink {
    0 => Wired,
    1 => Removed { insert: SwapAccessory, since: u64 ["unit=master_cycles"] },
    2 => Unidentified,
    3 => Identified { motor_ready: bool },
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PortAccessory {
    pub state: PortState,
    pub link: AccessoryLink,
    pub unlocked: bool,
    pub motor_on: bool,
}

wire_struct!(PortAccessory {
    state: PortState,
    link: AccessoryLink,
    unlocked: bool,
    motor_on: bool,
});

/// Controller Pak metadata kept in `machine.bin`; raw bank bytes live in
/// `media/pak{1..4}.mpk` outside the machine payload (R4 §5.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerPakMeta {
    /// Valid values: 1, 2, 4, 8, or 16 banks of 32 KiB.
    pub bank_count: u8,
    /// Valid range: `0..bank_count`.
    pub active_bank: u8,
}

wire_struct!(ControllerPakMeta {
    bank_count: u8 ["set=1|2|4|8|16"],
    active_bank: u8 ["range=0..bank_count"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PortEntry {
    pub accessory: PortAccessory,
    pub pak: Option<ControllerPakMeta>,
}

wire_struct!(PortEntry {
    accessory: PortAccessory,
    pak: Option<ControllerPakMeta>,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PortsSection {
    pub ports: [PortEntry; 4],
}

wire_struct!(PortsSection {
    ports: [PortEntry; 4] ["len=4; ports=1..=4"],
});

// ---------------------------------------------------------------------------
// Section 9: RDRAM (Spec R3 §6.1, R4 §5.2)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdramSection {
    /// Exactly 8 MiB of RDRAM in guest byte order.
    pub bytes: FixedBytes<RDRAM_BYTES>,
}

wire_struct!(RdramSection {
    bytes: FixedBytes<RDRAM_BYTES> ["len=8388608; guest_byte_order"],
});

// ---------------------------------------------------------------------------
// Section 10: Hidden coverage (Spec R3 §6.4)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HiddenCoveragePage {
    pub page_index: u32,
    pub slots: Box<[u32; HIDDEN_COVERAGE_PAGE_SLOTS]>,
}

wire_struct!(HiddenCoveragePage {
    page_index: u32 ["range=0..1024; unique_sorted"],
    slots: Box<[u32; HIDDEN_COVERAGE_PAGE_SLOTS]> ["len=4096"],
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HiddenRdpMemory {
    pub layout_bytes: u32,
    pub coverage_pages: BoundedVec<HiddenCoveragePage, MAX_HIDDEN_COVERAGE_PAGES, 16388>,
}

wire_struct!(HiddenRdpMemory {
    layout_bytes: u32 ["unit=bytes; nonzero"],
    coverage_pages: BoundedVec<HiddenCoveragePage, MAX_HIDDEN_COVERAGE_PAGES, 16388> ["max=1024"],
});

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HiddenSection {
    /// Presence of optional RDP hidden memory (distinct from `rdp.renderer_present`).
    pub memory_present: bool,
    pub memory: Option<HiddenRdpMemory>,
}

wire_struct!(HiddenSection {
    memory_present: bool,
    memory: Option<HiddenRdpMemory>,
});

// ---------------------------------------------------------------------------
// Section 11: Residual (Spec R3 §6, R4 §5.3, R4 §8)
// ---------------------------------------------------------------------------

/// Thread reference bound to the sole guest-kernel host thread on install (R3 §6.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SoleThreadRef {
    #[default]
    None,
    SoleThread,
}

wire_enum!(SoleThreadRef {
    0 => None,
    1 => SoleThread,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetraceSchedule {
    pub interval: u64,
    pub next_due: u64,
}

wire_struct!(RetraceSchedule {
    interval: u64 ["unit=master_cycles"],
    next_due: u64 ["unit=master_cycles"],
});

/// All 21 fields of `ViState` (`runtime/vi.rs`), floats encoded as exact IEEE-754 `u32` bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViManagerState {
    pub mode_ptr: Option<u32>,
    pub next_mode_ptr: Option<u32>,
    pub next_mode_resets_overrides: bool,
    pub special_features: Option<u32>,
    pub next_special_features: Option<u32>,
    pub x_scale_bits: Option<u32>,
    pub y_scale_bits: Option<u32>,
    pub next_x_scale_bits: Option<u32>,
    pub next_y_scale_bits: Option<u32>,
    pub blanked: bool,
    pub next_blanked: Option<bool>,
    pub fade: Option<u16>,
    pub next_fade: Option<Option<u16>>,
    pub repeat_line: bool,
    pub next_repeat_line: Option<bool>,
    pub current_framebuffer: Option<u32>,
    pub next_framebuffer: Option<u32>,
    pub swap_count: u64,
    pub retrace_target: Option<(u32, u32)>,
    pub retrace_count: u32,
    pub retrace_phase: u32,
}

wire_struct!(ViManagerState {
    mode_ptr: Option<u32>,
    next_mode_ptr: Option<u32>,
    next_mode_resets_overrides: bool,
    special_features: Option<u32>,
    next_special_features: Option<u32>,
    x_scale_bits: Option<u32> ["encoding=f32_bits_le"],
    y_scale_bits: Option<u32> ["encoding=f32_bits_le"],
    next_x_scale_bits: Option<u32> ["encoding=f32_bits_le"],
    next_y_scale_bits: Option<u32> ["encoding=f32_bits_le"],
    blanked: bool,
    next_blanked: Option<bool>,
    fade: Option<u16>,
    next_fade: Option<Option<u16>>,
    repeat_line: bool,
    next_repeat_line: Option<bool>,
    current_framebuffer: Option<u32> ["unit=rdram_offset"],
    next_framebuffer: Option<u32> ["unit=rdram_offset"],
    swap_count: u64,
    retrace_target: Option<(u32, u32)>,
    retrace_count: u32,
    retrace_phase: u32,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptSource {
    Sp,
    Si,
    Ai,
    Vi,
    Pi,
    Dp,
}

wire_enum!(InterruptSource {
    0 => Sp,
    1 => Si,
    2 => Ai,
    3 => Vi,
    4 => Pi,
    5 => Dp,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterruptOccurrence {
    pub source: InterruptSource,
    pub at: u64,
    pub event_sequence: u64,
}

wire_struct!(InterruptOccurrence {
    source: InterruptSource,
    at: u64 ["unit=master_cycles"],
    event_sequence: u64,
});

/// Only AI and VI events can exist at a quiet capture cut (Q-EV).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuietDeviceEvent {
    Ai { token: u64 },
    Vi { token: u64 },
}

wire_enum!(QuietDeviceEvent {
    0 => Ai { token: u64 },
    1 => Vi { token: u64 },
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduledEventEntry {
    pub at: u64,
    pub sequence: u64,
    pub event: QuietDeviceEvent,
}

wire_struct!(ScheduledEventEntry {
    at: u64 ["unit=master_cycles"],
    sequence: u64,
    event: QuietDeviceEvent,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeferredSaveProbeProgress {
    pub last_rom_dma_generation: Option<u64>,
    pub last_scan_at: Option<u64>,
    pub scans: u8,
}

wire_struct!(DeferredSaveProbeProgress {
    last_rom_dma_generation: Option<u64>,
    last_scan_at: Option<u64> ["unit=master_cycles"],
    scans: u8,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpYieldResponse {
    #[default]
    RunsToCompletion,
    FinishEarly {
        delay_cycles: u64,
    },
}

wire_enum!(SpYieldResponse {
    0 => RunsToCompletion,
    1 => FinishEarly { delay_cycles: u64 ["unit=master_cycles"] },
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControllerManagerState {
    pub initialized: bool,
    pub channels: u8,
}

wire_struct!(ControllerManagerState {
    initialized: bool,
    channels: u8,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingViMode {
    pub registers: [u32; 14],
    pub fields: [[u32; 5]; 2],
}

wire_struct!(PendingViMode {
    registers: [u32; 14] ["len=14"],
    fields: [[u32; 5]; 2] ["len=2x5"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LegacyMmioMirror {
    // AI
    pub ai_dram_addr: u32,
    pub ai_len: u32,
    pub ai_control: u32,
    pub ai_dacrate: u32,
    pub ai_bitrate: u32,
    pub ai_dma_pending: bool,
    // VI
    pub vi_current_line: u32,
    pub vi_status: u32,
    // PI
    pub pi_dram_addr: u32,
    pub pi_cart_addr: u32,
    pub pi_status: u32,
    // SI
    pub si_status: u32,
    // DP
    pub dp_start: u32,
    pub dp_end: u32,
    pub dp_current: u32,
    pub dp_status: u32,
    // MI
    pub mi_intr_mask: u32,
    pub mi_intr: u32,
    pub mi_mode: u32,
}

wire_struct!(LegacyMmioMirror {
    ai_dram_addr: u32,
    ai_len: u32,
    ai_control: u32,
    ai_dacrate: u32,
    ai_bitrate: u32,
    ai_dma_pending: bool,
    vi_current_line: u32,
    vi_status: u32,
    pi_dram_addr: u32,
    pi_cart_addr: u32,
    pi_status: u32,
    si_status: u32,
    dp_start: u32,
    dp_end: u32,
    dp_current: u32,
    dp_status: u32,
    mi_intr_mask: u32,
    mi_intr: u32,
    mi_mode: u32,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsTaskHeader {
    pub task_type: u32,
    pub flags: u32,
    pub ucode_boot: u32,
    pub ucode_boot_size: u32,
    pub ucode: u32,
    pub ucode_size: u32,
    pub ucode_data: u32,
    pub ucode_data_size: u32,
    pub dram_stack: u32,
    pub dram_stack_size: u32,
    pub output_buff: u32,
    pub output_buff_size: u32,
    pub data_ptr: u32,
    pub data_size: u32,
    pub yield_data_ptr: u32,
    pub yield_data_size: u32,
}

wire_struct!(OsTaskHeader {
    task_type: u32,
    flags: u32,
    ucode_boot: u32,
    ucode_boot_size: u32,
    ucode: u32,
    ucode_size: u32,
    ucode_data: u32,
    ucode_data_size: u32,
    dram_stack: u32,
    dram_stack_size: u32,
    output_buff: u32,
    output_buff_size: u32,
    data_ptr: u32,
    data_size: u32,
    yield_data_ptr: u32,
    yield_data_size: u32,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskMicrocodeDataIdentity {
    pub addr: u32,
    pub size: u32,
    pub sha256: [u8; 32],
}

wire_struct!(TaskMicrocodeDataIdentity {
    addr: u32,
    size: u32,
    sha256: [u8; 32] ["len=32"],
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RspTaskLineagePhase {
    #[default]
    Running,
    ResumeAuthorized,
    ResumeLoaded,
}

wire_enum!(RspTaskLineagePhase {
    0 => Running,
    1 => ResumeAuthorized,
    2 => ResumeLoaded,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoadedRspTask {
    pub task_addr: u32,
    pub admission_generation: u64,
    pub header: OsTaskHeader,
    pub resumed_data_identity: Option<TaskMicrocodeDataIdentity>,
}

wire_struct!(LoadedRspTask {
    task_addr: u32,
    admission_generation: u64,
    header: OsTaskHeader,
    resumed_data_identity: Option<TaskMicrocodeDataIdentity>,
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RspTaskLineageEntry {
    pub key: u32,
    pub admission_generation: u64,
    pub original_header: OsTaskHeader,
    pub data_identity: Option<TaskMicrocodeDataIdentity>,
    pub phase: RspTaskLineagePhase,
}

wire_struct!(RspTaskLineageEntry {
    key: u32 ["sorted_unique"],
    admission_generation: u64,
    original_header: OsTaskHeader,
    data_identity: Option<TaskMicrocodeDataIdentity>,
    phase: RspTaskLineagePhase,
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RspBootImageEntry {
    pub key: u32,
    pub bytes: BoundedBytes<MAX_RSP_BOOT_IMAGE_BYTES>,
}

wire_struct!(RspBootImageEntry {
    key: u32 ["sorted_unique"],
    bytes: BoundedBytes<MAX_RSP_BOOT_IMAGE_BYTES> ["max=4096"],
});

/// Residual RSP register overlay copies (`rebuild*` in R3 §6.3, kept residual in F26 per R4 §5.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RspOverlayRegisters {
    pub sp_status: u32,
    pub sp_semaphore: bool,
    pub dma_read_length: u32,
    pub dma_write_length: u32,
    pub dp_start: u32,
    pub dp_end: u32,
    pub dp_current: u32,
    pub dp_status: u32,
    pub dp_clock: u32,
    pub dp_busy: u32,
    pub dp_pipe_busy: u32,
    pub dp_tmem_busy: u32,
}

wire_struct!(RspOverlayRegisters {
    sp_status: u32,
    sp_semaphore: bool,
    dma_read_length: u32,
    dma_write_length: u32,
    dp_start: u32,
    dp_end: u32,
    dp_current: u32,
    dp_status: u32,
    dp_clock: u32,
    dp_busy: u32,
    dp_pipe_busy: u32,
    dp_tmem_busy: u32,
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepthSurface {
    pub address: u32,
    pub width: u32,
    pub height: u32,
    /// Packed depth cells: `z` (bits 0..18), `dz` (bits 18..22), `source` (bits 22..24, 0..=2).
    pub packed_cells: BoundedVec<u32, 4_194_304, 4>,
}

wire_struct!(DepthSurface {
    address: u32 ["unit=rdram_offset"],
    width: u32 ["nonzero"],
    height: u32 ["nonzero"],
    packed_cells: BoundedVec<u32, 4_194_304, 4> ["len=width*height; bitpack=z:18|dz:4|source(0..=2):2"],
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RendererResidual {
    pub tile_last_load_epochs: [Option<u64>; 8],
    pub tmem_next_load_epoch: u64,
    pub tmem_armed_load_sync: Option<u64>,
    pub tmem_valid: FixedBools<TMEM_BYTES>,
    pub tmem_last_load_epoch: Option<u64>,
    pub target_rows: BoundedVec<(u32, u32, u32), MAX_COLOR_IMAGE_ROWS, 12>,
    pub depth_surfaces: BoundedVec<DepthSurface, MAX_DEPTH_SURFACES, 16>,
    pub host_target_height: Option<u32>,
}

impl Default for RendererResidual {
    fn default() -> Self {
        Self {
            tile_last_load_epochs: [None; 8],
            tmem_next_load_epoch: 0,
            tmem_armed_load_sync: None,
            tmem_valid: FixedBools::zeroed(),
            tmem_last_load_epoch: None,
            target_rows: BoundedVec::default(),
            depth_surfaces: BoundedVec::default(),
            host_target_height: None,
        }
    }
}

wire_struct!(RendererResidual {
    tile_last_load_epochs: [Option<u64>; 8] ["len=8"],
    tmem_next_load_epoch: u64,
    tmem_armed_load_sync: Option<u64>,
    tmem_valid: FixedBools<TMEM_BYTES> ["len=4096"],
    tmem_last_load_epoch: Option<u64>,
    target_rows: BoundedVec<(u32, u32, u32), MAX_COLOR_IMAGE_ROWS, 12> ["max=8"],
    depth_surfaces: BoundedVec<DepthSurface, MAX_DEPTH_SURFACES, 16> ["max=64; agg_pixels<=4194304"],
    host_target_height: Option<u32>,
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidualSection {
    /// Context copies of CP0 Count and Compare (`rebuild*` in R3 §6.1 -> residual in F26).
    pub cpu_context_count: u32,
    pub cpu_context_compare: u32,
    pub shared_tlb: Option<[TlbEntry; 32]>,
    pub os_interrupt_mask: u32,
    pub thread_return_pc: Option<u32>,
    pub os_time_bias: u64,
    pub continuing: SoleThreadRef,
    pub continuing_interrupts_masked: bool,
    pub last_resumed_thread: SoleThreadRef,
    /// 6-bit RCP interrupt mask (0..=0x3f).
    pub rcp_interrupt_mask: u8,
    pub retrace: Option<RetraceSchedule>,
    pub vi_manager: ViManagerState,
    pub mi_interrupt_occurrences: [Option<InterruptOccurrence>; 6],
    pub next_ai_dma_id: u64,
    pub pending_vi: Option<u64>,
    pub events: BoundedVec<ScheduledEventEntry, MAX_SCHEDULED_EVENTS, 25>,
    pub next_event_sequence: u64,
    pub imem_generation: u64,
    pub completed_rom_to_rdram_dmas: u64,
    pub deferred_dom2_probe: DeferredSaveProbeProgress,
    pub deferred_eeprom_probe: DeferredSaveProbeProgress,
    pub sp_yield_response: SpYieldResponse,
    pub sp_full_sync: Option<u64>,
    pub flash_initialized: bool,
    pub controller_manager: ControllerManagerState,
    pub ai_next_buffer_bug_flag: bool,
    pub pending_vi_mode: Option<PendingViMode>,
    pub active_vi_mode: Option<PendingViMode>,
    pub pending_vi_control: Option<u32>,
    pub pending_vi_x_scale_bits: Option<u32>,
    pub pending_vi_y_scale_bits: Option<u32>,
    pub active_vi_x_scale_bits: u32,
    pub active_vi_y_scale_bits: u32,
    pub guest_running_thread_global: Option<u32>,
    pub guest_running_thread_global_mapped: Option<u32>,
    /// Separate FPC_CSR residual (R4 §8 E5 closed).
    pub separate_fpc_csr: Option<u32>,
    pub legacy_mmio: LegacyMmioMirror,
    pub rsp_boot_images: BoundedVec<RspBootImageEntry, MAX_RSP_BOOT_IMAGES, 8>,
    pub loaded_rsp_task: Option<LoadedRspTask>,
    pub next_rsp_task_admission_generation: u64,
    pub rsp_task_lineages: BoundedVec<RspTaskLineageEntry, MAX_RSP_TASK_LINEAGES, 78>,
    pub rsp_rdram_read_epoch: Option<u64>,
    pub rsp_overlay_registers: Option<RspOverlayRegisters>,
    pub renderer_residual: Option<Box<RendererResidual>>,
}

wire_struct!(ResidualSection {
    cpu_context_count: u32,
    cpu_context_compare: u32,
    shared_tlb: Option<[TlbEntry; 32]>,
    os_interrupt_mask: u32,
    thread_return_pc: Option<u32>,
    os_time_bias: u64,
    continuing: SoleThreadRef,
    continuing_interrupts_masked: bool,
    last_resumed_thread: SoleThreadRef,
    rcp_interrupt_mask: u8 ["range=0..=0x3f"],
    retrace: Option<RetraceSchedule>,
    vi_manager: ViManagerState,
    mi_interrupt_occurrences: [Option<InterruptOccurrence>; 6] ["len=6"],
    next_ai_dma_id: u64,
    pending_vi: Option<u64>,
    events: BoundedVec<ScheduledEventEntry, MAX_SCHEDULED_EVENTS, 25> ["max=8; q_ev_only_ai_vi"],
    next_event_sequence: u64,
    imem_generation: u64,
    completed_rom_to_rdram_dmas: u64,
    deferred_dom2_probe: DeferredSaveProbeProgress,
    deferred_eeprom_probe: DeferredSaveProbeProgress,
    sp_yield_response: SpYieldResponse,
    sp_full_sync: Option<u64>,
    flash_initialized: bool,
    controller_manager: ControllerManagerState,
    ai_next_buffer_bug_flag: bool,
    pending_vi_mode: Option<PendingViMode>,
    active_vi_mode: Option<PendingViMode>,
    pending_vi_control: Option<u32>,
    pending_vi_x_scale_bits: Option<u32> ["encoding=f32_bits_le"],
    pending_vi_y_scale_bits: Option<u32> ["encoding=f32_bits_le"],
    active_vi_x_scale_bits: u32 ["encoding=f32_bits_le"],
    active_vi_y_scale_bits: u32 ["encoding=f32_bits_le"],
    guest_running_thread_global: Option<u32> ["unit=rdram_offset"],
    guest_running_thread_global_mapped: Option<u32> ["unit=vaddr32"],
    separate_fpc_csr: Option<u32>,
    legacy_mmio: LegacyMmioMirror,
    rsp_boot_images: BoundedVec<RspBootImageEntry, MAX_RSP_BOOT_IMAGES, 8> ["max=64"],
    loaded_rsp_task: Option<LoadedRspTask>,
    next_rsp_task_admission_generation: u64,
    rsp_task_lineages: BoundedVec<RspTaskLineageEntry, MAX_RSP_TASK_LINEAGES, 78> ["max=64"],
    rsp_rdram_read_epoch: Option<u64>,
    rsp_overlay_registers: Option<RspOverlayRegisters>,
    renderer_residual: Option<Box<RendererResidual>>,
});

// ---------------------------------------------------------------------------
// Complete F26 Machine
// ---------------------------------------------------------------------------

/// Version 26 complete machine payload (`machine.bin` body after header).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub timing: TimingSection,
    pub cpu: CpuSection,
    pub clocks: ClocksSection,
    pub rcp: RcpSection,
    pub rsp: RspSection,
    pub rdp: RdpSection,
    pub cart: CartSection,
    pub ports: PortsSection,
    pub rdram: RdramSection,
    pub hidden: HiddenSection,
    pub residual: ResidualSection,
}

wire_struct!(Machine {
    timing: TimingSection,
    cpu: CpuSection,
    clocks: ClocksSection,
    rcp: RcpSection,
    rsp: RspSection,
    rdp: RdpSection,
    cart: CartSection,
    ports: PortsSection,
    rdram: RdramSection,
    hidden: HiddenSection,
    residual: ResidualSection,
});

impl Machine {
    /// Encode `FN64MACH` header, format `26u32le`, and all 11 sections.
    pub fn encode_payload(&self) -> Vec<u8> {
        let mut writer = WireWriter::with_capacity(RDRAM_BYTES + 32 * 1024);
        writer.write_raw(&MACHINE_MAGIC);
        writer.write_u32(FORMAT_VERSION);
        self.encode(&mut writer);
        writer.into_bytes()
    }

    /// Decode `machine.bin` at format 26, rejecting wrong magic, wrong version,
    /// truncated inputs, and trailing bytes.
    pub fn decode_payload(bytes: &[u8]) -> Result<Self, WireDecodeError> {
        let mut reader = WireReader::new(bytes);
        let magic = reader.take_array::<8>("machine magic")?;
        if magic != MACHINE_MAGIC {
            return Err(WireDecodeError::InvalidMagic);
        }
        let format = reader.read_u32("machine format")?;
        if format != FORMAT_VERSION {
            return Err(WireDecodeError::UnsupportedFormat {
                found: format,
                current: FORMAT_VERSION,
            });
        }
        let machine = Self::decode(&mut reader)?;
        reader.finish()?;
        Ok(machine)
    }

    /// Apply R4 §5.4 timing compatibility rules in-place when loading onto a
    /// live session running `(live_clock, live_rdp_policy)`.
    pub fn adapt_timing_for_live(
        &mut self,
        live_clock: &str,
        live_rdp_policy: &str,
        live_non_default_dev_switch: bool,
    ) -> Result<TimingResolution, TimingCompatError> {
        let resolution = resolve_timing_compatibility(
            self.timing.clock.as_str(),
            self.timing.rdp_policy.as_str(),
            live_clock,
            live_rdp_policy,
            live_non_default_dev_switch,
        )?;
        if let TimingResolution::AdaptToCurrent {
            reset_predecessor: true,
            ..
        } = &resolution
        {
            self.timing.predecessor = None;
            if let Ok(c) = BoundedAscii::try_new(live_clock) {
                self.timing.clock = c;
            }
            if let Ok(p) = BoundedAscii::try_new(live_rdp_policy) {
                self.timing.rdp_policy = p;
            }
        }
        Ok(resolution)
    }

    /// Compute exact encoded `machine.bin` byte length without heap allocation.
    pub fn encoded_payload_len(&self) -> usize {
        let mut counter = WireWriter::counting();
        counter.write_raw(&MACHINE_MAGIC);
        counter.write_u32(FORMAT_VERSION);
        self.encode(&mut counter);
        counter.written_len()
    }

    /// Validate wire-representable machine invariants (Spec R3 §11.2).
    pub fn validate(&self) -> Result<(), ValidationError> {
        // Timing ASCII identifiers (must satisfy BoundedAscii invariants before encode).
        validate_bounded_ascii(self.timing.clock.as_str(), 64, "timing.clock")?;
        validate_bounded_ascii(self.timing.rdp_policy.as_str(), 96, "timing.rdp_policy")?;

        // CPU invariants
        if self.cpu.gprs[0] != 0 {
            return Err(ValidationError::Range {
                field: "cpu.gprs[0]",
                value: self.cpu.gprs[0],
                reason: "MIPS $zero register must be 0",
            });
        }
        if self.cpu.cop0_wired >= 32 {
            return Err(ValidationError::Range {
                field: "cpu.cop0_wired",
                value: u64::from(self.cpu.cop0_wired),
                reason: "COP0 Wired must be in 0..=31",
            });
        }
        if self.clocks.cp0_count_phase > 1 {
            return Err(ValidationError::Range {
                field: "clocks.cp0_count_phase",
                value: u64::from(self.clocks.cp0_count_phase),
                reason: "Count half-rate phase must be 0 or 1",
            });
        }
        if self.residual.rcp_interrupt_mask & !0x3F != 0 {
            return Err(ValidationError::Range {
                field: "residual.rcp_interrupt_mask",
                value: u64::from(self.residual.rcp_interrupt_mask),
                reason: "RCP interrupt mask only uses bits 0..6",
            });
        }

        // DPC 24-bit counters
        for (field, val) in [
            ("rcp.dpc.clock", self.rcp.dpc.clock),
            ("rcp.dpc.busy", self.rcp.dpc.busy),
            ("rcp.dpc.pipe_busy", self.rcp.dpc.pipe_busy),
            ("rcp.dpc.tmem_busy", self.rcp.dpc.tmem_busy),
        ] {
            if val > 0x00FF_FFFF {
                return Err(ValidationError::Range {
                    field,
                    value: u64::from(val),
                    reason: "DPC counter exceeds 24-bit width",
                });
            }
        }
        if self.rcp.sp_pc > 0x0FFF {
            return Err(ValidationError::Range {
                field: "rcp.sp_pc",
                value: u64::from(self.rcp.sp_pc),
                reason: "SP PC must fit in 12-bit IMEM address space",
            });
        }

        // RDRAM fixed size
        if self.rdram.bytes.as_slice().len() != RDRAM_BYTES {
            return Err(ValidationError::Invariant {
                what: "rdram.bytes",
                reason: "RDRAM must be exactly 8 MiB",
            });
        }

        // Ports & Controller Pak metadata
        for entry in &self.ports.ports {
            if let Some(pak) = entry.pak {
                if !matches!(pak.bank_count, 1 | 2 | 4 | 8 | 16) {
                    return Err(ValidationError::Range {
                        field: "ports.pak.bank_count",
                        value: u64::from(pak.bank_count),
                        reason: "Controller Pak bank_count must be 1, 2, 4, 8, or 16",
                    });
                }
                if pak.active_bank >= pak.bank_count {
                    return Err(ValidationError::Range {
                        field: "ports.pak.active_bank",
                        value: u64::from(pak.active_bank),
                        reason: "Controller Pak active_bank must be < bank_count",
                    });
                }
            }
        }

        // Q-EV wire-representable event invariants (R3 §3.4 & §11.2, R4 §5.3)
        self.validate_q_ev()?;

        // RSP presence alignment with residual overlay registers
        let rsp_has_image = !matches!(self.rsp.interpreter, RspInterpreter::Reset);
        if self.residual.rsp_overlay_registers.is_some() != rsp_has_image
            || self.residual.rsp_rdram_read_epoch.is_some() != rsp_has_image
        {
            return Err(ValidationError::Invariant {
                what: "rsp",
                reason: "rsp_overlay_registers and rsp_rdram_read_epoch presence must match non-Reset interpreter",
            });
        }

        // Bounded collection limits (enforced before encode so write_archive never panics).
        if self.residual.events.0.len() > MAX_SCHEDULED_EVENTS as usize {
            return Err(ValidationError::Range {
                field: "residual.events",
                value: self.residual.events.0.len() as u64,
                reason: "events count exceeds max 8",
            });
        }
        if self.residual.rsp_boot_images.0.len() > MAX_RSP_BOOT_IMAGES as usize {
            return Err(ValidationError::Range {
                field: "residual.rsp_boot_images",
                value: self.residual.rsp_boot_images.0.len() as u64,
                reason: "rsp_boot_images count exceeds max 64",
            });
        }
        for img in &self.residual.rsp_boot_images.0 {
            if img.bytes.0.len() > MAX_RSP_BOOT_IMAGE_BYTES as usize {
                return Err(ValidationError::Range {
                    field: "residual.rsp_boot_images.bytes",
                    value: img.bytes.0.len() as u64,
                    reason: "rsp boot image exceeds max 4096 bytes",
                });
            }
        }
        if self.residual.rsp_task_lineages.0.len() > MAX_RSP_TASK_LINEAGES as usize {
            return Err(ValidationError::Range {
                field: "residual.rsp_task_lineages",
                value: self.residual.rsp_task_lineages.0.len() as u64,
                reason: "rsp_task_lineages count exceeds max 64",
            });
        }

        // Sorted & unique keys in residual maps
        validate_strictly_sorted_keys(
            self.residual.rsp_boot_images.0.iter().map(|e| e.key),
            "residual.rsp_boot_images",
        )?;
        validate_strictly_sorted_keys(
            self.residual.rsp_task_lineages.0.iter().map(|e| e.key),
            "residual.rsp_task_lineages",
        )?;

        // RDP renderer + hidden memory invariants
        if self.rdp.renderer_present != self.rdp.renderer.is_some() {
            return Err(ValidationError::Invariant {
                what: "rdp.renderer_present",
                reason: "renderer_present flag must match renderer Option presence",
            });
        }
        if self.rdp.renderer_present != self.residual.renderer_residual.is_some() {
            return Err(ValidationError::Invariant {
                what: "residual.renderer_residual",
                reason: "renderer_residual presence must match rdp.renderer_present",
            });
        }
        if let Some(renderer) = &self.rdp.renderer {
            validate_rdp_renderer(renderer)?;
        }
        if self.hidden.memory_present != self.hidden.memory.is_some() {
            return Err(ValidationError::Invariant {
                what: "hidden.memory_present",
                reason: "memory_present flag must match hidden.memory Option presence",
            });
        }
        if let Some(mem) = &self.hidden.memory {
            validate_hidden_memory(mem)?;
        }
        if let Some(res) = &self.residual.renderer_residual {
            if res.target_rows.0.len() > MAX_COLOR_IMAGE_ROWS as usize {
                return Err(ValidationError::Range {
                    field: "residual.renderer_residual.target_rows",
                    value: res.target_rows.0.len() as u64,
                    reason: "target_rows count exceeds max 8",
                });
            }
            if res.depth_surfaces.0.len() > MAX_DEPTH_SURFACES as usize {
                return Err(ValidationError::Range {
                    field: "residual.renderer_residual.depth_surfaces",
                    value: res.depth_surfaces.0.len() as u64,
                    reason: "depth_surfaces count exceeds max 64",
                });
            }
            validate_depth_surfaces(&res.depth_surfaces.0)?;
        }

        // Enforce the container reader's 32 MiB encoded payload cap before writing.
        let encoded_len = self.encoded_payload_len();
        if encoded_len > MAX_MACHINE_PAYLOAD_BYTES {
            return Err(ValidationError::Range {
                field: "machine.encoded_bytes",
                value: encoded_len as u64,
                reason: "encoded machine payload exceeds 32 MiB cap",
            });
        }

        Ok(())
    }

    fn validate_q_ev(&self) -> Result<(), ValidationError> {
        let now = self.clocks.sim_time;
        let events = &self.residual.events.0;

        // Strictly ordered by (at, sequence), unique sequences < next_event_sequence.
        let mut seen_seq = BTreeSet::new();
        let mut ai_events = 0usize;
        let mut vi_events = 0usize;
        for (idx, entry) in events.iter().enumerate() {
            if idx > 0 {
                let prev = &events[idx - 1];
                if (prev.at, prev.sequence) >= (entry.at, entry.sequence) {
                    return Err(ValidationError::Invariant {
                        what: "residual.events",
                        reason: "events must be strictly ordered by (at, sequence)",
                    });
                }
            }
            if !seen_seq.insert(entry.sequence) || entry.sequence >= self.residual.next_event_sequence {
                return Err(ValidationError::Invariant {
                    what: "residual.events",
                    reason: "event sequences must be unique and < next_event_sequence",
                });
            }
            match entry.event {
                QuietDeviceEvent::Ai { .. } => ai_events += 1,
                QuietDeviceEvent::Vi { .. } => vi_events += 1,
            }
        }

        if self.rcp.queued_ai.is_some() && self.rcp.current_ai.is_none() {
            return Err(ValidationError::Invariant {
                what: "rcp.queued_ai",
                reason: "queued_ai requires current_ai",
            });
        }
        if let Some(queued) = self.rcp.queued_ai {
            if queued.id >= self.residual.next_ai_dma_id {
                return Err(ValidationError::Invariant {
                    what: "rcp.queued_ai",
                    reason: "queued_ai.id must be < next_ai_dma_id",
                });
            }
        }

        if let Some(current) = self.rcp.current_ai {
            if current.id >= self.residual.next_ai_dma_id {
                return Err(ValidationError::Invariant {
                    what: "rcp.current_ai",
                    reason: "current_ai.id must be < next_ai_dma_id",
                });
            }
            let running = self.rcp.ai_bitrate != 0
                && (self.rcp.ai_control & 1 != 0 || current.request.len == 0);
            if running {
                if !(current.started_at <= now && now < current.deadline) {
                    return Err(ValidationError::Invariant {
                        what: "rcp.current_ai",
                        reason: "timed current_ai requires started_at <= now < deadline",
                    });
                }
                let matches = events.iter().filter(|e| {
                    e.at == current.deadline
                        && e.sequence == current.token
                        && matches!(e.event, QuietDeviceEvent::Ai { token } if token == current.token)
                });
                if matches.count() != 1 || ai_events != 1 {
                    return Err(ValidationError::Invariant {
                        what: "rcp.current_ai",
                        reason: "timed current_ai must own exactly one matching Ai event",
                    });
                }
            } else {
                // Dormant AI slot: nonzero length, CONTROL off or bitrate == 0, owns NO Ai event.
                if current.request.len == 0
                    || current.started_at != current.deadline
                    || current.deadline > now
                    || ai_events != 0
                {
                    return Err(ValidationError::Invariant {
                        what: "rcp.current_ai",
                        reason: "dormant current_ai must have len != 0, started_at == deadline <= now, and 0 Ai events",
                    });
                }
            }
        } else if ai_events != 0 {
            return Err(ValidationError::Invariant {
                what: "residual.events",
                reason: "Ai event present with no current_ai",
            });
        }

        if self.rcp.vi_field_interval.is_some() {
            let Some(vi_token) = self.residual.pending_vi else {
                return Err(ValidationError::Invariant {
                    what: "residual.pending_vi",
                    reason: "armed VI requires pending_vi token",
                });
            };
            let matches = events.iter().filter(|e| {
                e.sequence == vi_token
                    && e.at > now
                    && matches!(e.event, QuietDeviceEvent::Vi { token } if token == vi_token)
            });
            if matches.count() != 1 || vi_events != 1 {
                return Err(ValidationError::Invariant {
                    what: "residual.events",
                    reason: "armed VI must own exactly one future Vi event with matching token",
                });
            }
        } else if self.residual.pending_vi.is_some() || vi_events != 0 {
            return Err(ValidationError::Invariant {
                what: "residual.pending_vi",
                reason: "disarmed VI must have no pending_vi token and 0 Vi events",
            });
        }

        Ok(())
    }

    /// Construct a minimal valid synthetic F26 machine (zero ROM content).
    pub fn minimal_valid() -> Self {
        let mut rdram = FixedBytes::zeroed();
        // Deterministic synthetic non-zero sentinel pattern at offset 0x1000.
        rdram.as_mut_slice()[0x1000..0x1010].copy_from_slice(b"FN64SYNTHETICV26");
        Self {
            timing: TimingSection {
                clock: BoundedAscii::try_new(CURRENT_DEFAULT_CLOCK).expect("valid clock name"),
                rdp_policy: BoundedAscii::try_new(CURRENT_DEFAULT_RDP_POLICY)
                    .expect("valid policy name"),
                predecessor: None,
                icache_tags: Box::new([0; ICACHE_LINES]),
                dcache_tags: Box::new([0; DCACHE_LINES]),
            },
            cpu: CpuSection {
                pc: 0x8000_1000,
                wide_pc: None,
                gprs: [0; 32],
                hi: 0,
                lo: 0,
                physical_fgrs: [0; 32],
                fcsr: 0,
                ll_bit: false,
                cop0_cond: false,
                cop0_status: 0x2400_0001,
                cop0_cause: 0,
                cop0_epc: 0,
                cop0_error_epc: 0,
                cop0_badvaddr: 0,
                cop0_context: 0,
                cop0_xcontext: 0,
                cop0_index: 0,
                cop0_entry_lo0: 0,
                cop0_entry_lo1: 0,
                cop0_page_mask: 0,
                cop0_wired: 0,
                cop0_entry_hi: 0,
                cop0_random_phase: 0,
                cop0_watch_lo: 0,
                cop0_watch_hi: 0,
                cop0_config: 0x7006_E463,
                cop0_tag_lo: 0,
                cop0_ll_addr: 0,
                cop0_perr: 0,
                cop0_write_latch: 0,
                cop2_latch: 0,
                tlb_entries: [TlbEntry::default(); 32],
            },
            clocks: ClocksSection {
                sim_time: 1_562_500,
                cp0_count: 781_250,
                cp0_count_phase: 0,
                cp0_compare: 0,
                cp0_timer_pending: false,
            },
            rcp: RcpSection {
                pi_dram_addr: 0,
                pi_cart_addr: 0,
                pi_status: 0,
                pi_domain1: PiDomainTiming::default(),
                pi_domain2: PiDomainTiming::default(),
                pi_buffer: FixedBytes::zeroed(),
                pi_bus_latch: 0,
                mi_pending: 0,
                mi_mask: 0,
                ai_dram_addr: 0,
                ai_control: 0,
                ai_dacrate: 0,
                ai_bitrate: 0,
                ai_dma_address_carry: false,
                current_ai: None,
                queued_ai: None,
                vi_registers: [0; 14],
                tv_type: Some(TvType::Ntsc),
                vi_field_interval: Some(1_562_500),
                vi_epoch: 0,
                si_dram_addr: 0,
                si_word_addr: 0,
                si_word_data: 0,
                si_dma_error: false,
                pif_ram: [0; PIF_RAM_BYTES],
                joybus_frame_configured: false,
                rdram_chips: [RdramChip::default(); 4],
                diagnostics: DiagnosticRegisters::default(),
                dmem: FixedBytes::zeroed(),
                imem: FixedBytes::zeroed(),
                sp_mem_addr: 0,
                sp_dram_addr: 0,
                sp_dma_readback: SpDmaReadback::default(),
                sp_status: 0x0001, // SP_STATUS_HALT
                sp_pc: 0,
                sp_semaphore: false,
                dpc: DpcRegisters::default(),
            },
            rsp: RspSection {
                interpreter: RspInterpreter::Reset,
            },
            rdp: RdpSection {
                work_drawing: [None; 4],
                renderer_present: false,
                renderer: None,
            },
            cart: CartSection {
                chip_kind: CartridgeChipKind::None,
                flash: FlashRegisters::default(),
            },
            ports: PortsSection::default(),
            rdram: RdramSection { bytes: rdram },
            hidden: HiddenSection {
                memory_present: false,
                memory: None,
            },
            residual: ResidualSection {
                cpu_context_count: 781_250,
                cpu_context_compare: 0,
                shared_tlb: None,
                os_interrupt_mask: 0,
                thread_return_pc: None,
                os_time_bias: 0,
                continuing: SoleThreadRef::None,
                continuing_interrupts_masked: false,
                last_resumed_thread: SoleThreadRef::SoleThread,
                rcp_interrupt_mask: 0,
                retrace: None,
                vi_manager: ViManagerState::default(),
                mi_interrupt_occurrences: [None; 6],
                next_ai_dma_id: 1,
                pending_vi: Some(1),
                events: BoundedVec(vec![ScheduledEventEntry {
                    at: 3_125_000,
                    sequence: 1,
                    event: QuietDeviceEvent::Vi { token: 1 },
                }]),
                next_event_sequence: 2,
                imem_generation: 0,
                completed_rom_to_rdram_dmas: 0,
                deferred_dom2_probe: DeferredSaveProbeProgress::default(),
                deferred_eeprom_probe: DeferredSaveProbeProgress::default(),
                sp_yield_response: SpYieldResponse::RunsToCompletion,
                sp_full_sync: None,
                flash_initialized: false,
                controller_manager: ControllerManagerState::default(),
                ai_next_buffer_bug_flag: false,
                pending_vi_mode: None,
                active_vi_mode: None,
                pending_vi_control: None,
                pending_vi_x_scale_bits: None,
                pending_vi_y_scale_bits: None,
                active_vi_x_scale_bits: 1.0_f32.to_bits(),
                active_vi_y_scale_bits: 1.0_f32.to_bits(),
                guest_running_thread_global: None,
                guest_running_thread_global_mapped: None,
                separate_fpc_csr: None,
                legacy_mmio: LegacyMmioMirror::default(),
                rsp_boot_images: BoundedVec::default(),
                loaded_rsp_task: None,
                next_rsp_task_admission_generation: 1,
                rsp_task_lineages: BoundedVec::default(),
                rsp_rdram_read_epoch: None,
                rsp_overlay_registers: None,
                renderer_residual: None,
            },
        }
    }
}

fn validate_strictly_sorted_keys(
    keys: impl Iterator<Item = u32>,
    what: &'static str,
) -> Result<(), ValidationError> {
    let mut prev: Option<u32> = None;
    for key in keys {
        if let Some(p) = prev {
            if key <= p {
                return Err(ValidationError::Invariant {
                    what,
                    reason: "keys must be strictly ascending and unique",
                });
            }
        }
        prev = Some(key);
    }
    Ok(())
}

fn validate_bounded_ascii(
    s: &str,
    max_len: usize,
    field: &'static str,
) -> Result<(), ValidationError> {
    if s.is_empty() || s.len() > max_len {
        return Err(ValidationError::Range {
            field,
            value: s.len() as u64,
            reason: "ASCII identifier length out of bounds",
        });
    }
    if !s.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(ValidationError::Invariant {
            what: field,
            reason: "identifier must be printable ASCII (0x21..=0x7E)",
        });
    }
    Ok(())
}

fn validate_physical_address(
    addr: PhysicalAddress,
    max_layout_bytes: u32,
    field: &'static str,
) -> Result<(), ValidationError> {
    if addr.layout_bytes == 0 || addr.layout_bytes > max_layout_bytes {
        return Err(ValidationError::Range {
            field,
            value: u64::from(addr.layout_bytes),
            reason: "layout_bytes must be in 1..=16 MiB",
        });
    }
    if addr.address >= addr.layout_bytes {
        return Err(ValidationError::Range {
            field,
            value: u64::from(addr.address),
            reason: "physical address must be < layout_bytes",
        });
    }
    Ok(())
}

fn validate_rdp_renderer(r: &RdpRendererState) -> Result<(), ValidationError> {
    if let Some(ci) = r.color_image {
        validate_physical_address(
            ci.address,
            RDP_BUS_LAYOUT_MAX_BYTES,
            "rdp.color_image.address",
        )?;
    }
    if let Some(zi) = r.z_image {
        validate_physical_address(
            zi.address,
            RDP_BUS_LAYOUT_MAX_BYTES,
            "rdp.z_image.address",
        )?;
    }
    if let Some(ti) = r.texture_image {
        validate_physical_address(
            ti.address,
            RDP_BUS_LAYOUT_MAX_BYTES,
            "rdp.texture_image.address",
        )?;
        if ti.packet_layout_bytes == 0 || ti.packet_layout_bytes > RDRAM_BYTES as u32 {
            return Err(ValidationError::Range {
                field: "rdp.texture_image.packet_layout_bytes",
                value: u64::from(ti.packet_layout_bytes),
                reason: "packet_layout_bytes must be in 1..=8 MiB",
            });
        }
    }
    if let Some(sc) = r.scissor {
        if sc.mode > 3 {
            return Err(ValidationError::Range {
                field: "rdp.scissor.mode",
                value: u64::from(sc.mode),
                reason: "scissor mode must be in 0..=3",
            });
        }
    }
    for tile in &r.tiles {
        if let Some(desc) = tile.descriptor {
            if desc.tmem_word >= 512 {
                return Err(ValidationError::Range {
                    field: "rdp.tiles.descriptor.tmem_word",
                    value: u64::from(desc.tmem_word),
                    reason: "TMEM word address must be in 0..=511",
                });
            }
            if desc.palette > 15 || desc.mask_s > 15 || desc.mask_t > 15 || desc.shift_s > 15 || desc.shift_t > 15 {
                return Err(ValidationError::Invariant {
                    what: "rdp.tiles.descriptor",
                    reason: "palette/mask/shift nibbles must be in 0..=15",
                });
            }
        }
        if let Some(sz) = tile.size {
            if sz.low_s >= 4096 || sz.low_t >= 4096 || sz.high_s >= 4096 || sz.high_t >= 4096 {
                return Err(ValidationError::Invariant {
                    what: "rdp.tiles.size",
                    reason: "tile coordinates must fit in 12 bits (0..=4095)",
                });
            }
        }
    }
    Ok(())
}

fn validate_hidden_memory(mem: &HiddenRdpMemory) -> Result<(), ValidationError> {
    if mem.layout_bytes == 0 || mem.layout_bytes > RDRAM_BYTES as u32 {
        return Err(ValidationError::Range {
            field: "hidden.memory.layout_bytes",
            value: u64::from(mem.layout_bytes),
            reason: "layout_bytes must be in 1..=8 MiB",
        });
    }
    if mem.coverage_pages.0.len() > MAX_HIDDEN_COVERAGE_PAGES as usize {
        return Err(ValidationError::Range {
            field: "hidden.memory.coverage_pages",
            value: mem.coverage_pages.0.len() as u64,
            reason: "coverage_pages count exceeds max 1024",
        });
    }
    let max_pages = (mem.layout_bytes as usize / 2).div_ceil(HIDDEN_COVERAGE_PAGE_SLOTS);
    let mut prev: Option<u32> = None;
    for page in &mem.coverage_pages.0 {
        if (page.page_index as usize) >= max_pages {
            return Err(ValidationError::Range {
                field: "hidden.memory.coverage_pages.page_index",
                value: u64::from(page.page_index),
                reason: "coverage page index exceeds layout page count",
            });
        }
        if let Some(p) = prev {
            if page.page_index <= p {
                return Err(ValidationError::Invariant {
                    what: "hidden.memory.coverage_pages",
                    reason: "coverage page indices must be strictly ascending and unique",
                });
            }
        }
        prev = Some(page.page_index);
    }
    Ok(())
}

fn validate_depth_surfaces(surfaces: &[DepthSurface]) -> Result<(), ValidationError> {
    let mut total_pixels: u64 = 0;
    for surf in surfaces {
        if surf.width == 0 || surf.height == 0 {
            return Err(ValidationError::Invariant {
                what: "residual.renderer_residual.depth_surfaces",
                reason: "depth surface dimensions must be nonzero",
            });
        }
        let pixels = u64::from(surf.width)
            .checked_mul(u64::from(surf.height))
            .ok_or(ValidationError::Invariant {
                what: "depth_surfaces",
                reason: "pixel count overflow",
            })?;
        if pixels != surf.packed_cells.0.len() as u64 {
            return Err(ValidationError::Invariant {
                what: "depth_surfaces",
                reason: "packed_cells length must equal width * height",
            });
        }
        total_pixels = total_pixels
            .checked_add(pixels)
            .ok_or(ValidationError::Invariant {
                what: "depth_surfaces",
                reason: "aggregate depth pixel count overflow",
            })?;
        if total_pixels > MAX_DEPTH_TOTAL_PIXELS {
            return Err(ValidationError::Range {
                field: "depth_surfaces.total_pixels",
                value: total_pixels,
                reason: "aggregate depth surface pixels exceed budget",
            });
        }
        for &cell in &surf.packed_cells.0 {
            // bits 0..18 = z, bits 18..22 = dz, bits 22..24 = source (0..=2), bits 24..32 = 0
            let source = (cell >> 22) & 0x3;
            let high = cell >> 24;
            if source > 2 || high != 0 {
                return Err(ValidationError::Range {
                    field: "depth_surfaces.packed_cells",
                    value: u64::from(cell),
                    reason: "invalid depth cell source tag or nonzero reserved bits",
                });
            }
        }
    }
    Ok(())
}

/// Generate the canonical schema text directly from the `v26::Machine` codec.
/// Must match `crates/fn64-save-format/schema/26.txt` byte-for-byte.
pub fn schema_text() -> String {
    let mut writer = SchemaWriter::new();
    writer.line("fn64-machine-schema v1");
    writer.line("header: magic=FN64MACH(8 bytes), format=u32le(26)");
    writer.line("root: struct Machine");
    Machine::write_schema_body(&mut writer);
    writer.into_string()
}
