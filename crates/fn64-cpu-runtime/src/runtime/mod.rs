//! The typed runtime that emitted Rust targets: [`RecompContext`] (the CPU
//! register file) and [`Rdram`] (a checked memory view).
//!
//! # Why this exists (the whole point of `-rs`)
//!
//! The N64Recomp C output reaches memory through raw macros like
//! `*(int16_t*)(rdram + (((reg + off) ^ 2) - 0x…80000000))` — a pointer cast
//! and a hand-written byte swizzle at every access. That is exactly the
//! byte-reinterpret bug class this project has been paying for. Here the
//! swizzle lives in ONE place, expressed as safe indexing on a `&mut [u8]`,
//! and every emitted access goes through a *typed method* (`load_w`,
//! `store_h`, …). No emitted code ever casts a pointer. `#![forbid(unsafe_code)]`
//! at the crate root makes that structural, not merely a convention.
//!
//! # Semantic model (matches N64Recomp's `recomp.h`, clean-room from the ISA)
//!
//! - A GPR is a 64-bit value (`gpr = uint64_t` in the C). 32-bit results are
//!   sign-extended into it (that is what `S32`/`ADD32` do). We store GPRs as
//!   `u64` and expose typed read/write helpers.
//! - Zero- or sign-extended KSEG0/KSEG1 addresses in the physical RDRAM
//!   window map through their shared low-29-bit physical offset. Canonical
//!   32-bit mapped data addresses use the context's recorded TLB entries;
//!   instruction fetch has a separate physical-address result so architectural
//!   PCs are never reused as admitted code identity. The arbitrary-PC data
//!   path classifies the VR4300's 32- and 64-bit segments before either TLB or
//!   direct-physical translation; instruction PCs remain a 32-bit schema.
//! - Word accesses use the host-native representation used by the ABI buffer;
//!   sub-word accesses XOR the byte offset: halfword `^2`, byte `^3`. This is
//!   the N64's big-endian view over a little-endian host buffer. It is applied
//!   here in one spot, in [`Rdram`].

/// The recompiled-CPU register context: 32 general-purpose registers plus the
/// HI/LO multiply-divide pair. `$zero` (index 0) reads as 0 and ignores writes.
///
/// GPRs are stored as `u64` to hold the sign-extended 64-bit values MIPS
/// keeps; the typed accessors ([`RecompContext::r`], [`RecompContext::set_r32`],
/// …) enforce the sign/zero-extension contract so emitted code never open-codes
/// a cast.
/// One raw TLB entry as staged by the COP0 registers at `tlbwi` time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TlbEntryRaw {
    pub page_mask: u32,
    pub entry_hi: u64,
    pub entry_lo0: u32,
    pub entry_lo1: u32,
}

/// One issued register-targeted control transfer retained for divergence
/// diagnosis. `target_pc` is captured before the delay slot; the architectural
/// snapshot is taken after that slot retires and immediately before dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndirectTransferObservation {
    pub source_bank: u64,
    pub source_pc: u32,
    pub source_register: u8,
    pub target_pc: u32,
    pub link_pc: Option<u32>,
    pub gprs: [u64; 32],
    pub hi: u64,
    pub lo: u64,
    pub cop0_status: u32,
    pub cop0_cause: u32,
    pub cop0_epc: u32,
}

/// Direction of one guest data-memory translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataAccessKind {
    Load,
    Store,
}

/// Why a mapped guest data address did not translate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlbFaultKind {
    Refill,
    Invalid,
    Modified,
}

/// Typed result of a failed TLB translation before any memory side effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TlbFault {
    pub vaddr: u64,
    pub access: DataAccessKind,
    pub kind: TlbFaultKind,
    /// A first-level refill for this access uses the XTLB refill vector.
    pub extended: bool,
}

/// Address selected by the VR4300's 32-bit data-address translation rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranslatedDataAddress {
    /// KSEG0/KSEG1 keep their existing direct virtual form.
    Direct(u64),
    /// XKPHYS, or ERL's low user window, selected this physical address
    /// without consulting the TLB.
    DirectPhysical(u32),
    /// A mapped segment selected this physical byte address through the TLB.
    Mapped(u32),
}

/// Physical instruction-word address selected by the VR4300's 32-bit fetch
/// translation rules.
///
/// This deliberately has no direct-segment variant: KSEG0/KSEG1 are aliases
/// only at the architectural VA layer. Code admission and generation identity
/// are always qualified by the resulting physical word address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranslatedInstructionAddress(u32);

impl TranslatedInstructionAddress {
    pub const fn new(physical: u32) -> Self {
        Self(physical)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Fail-closed result for tooling which must inspect TLB geometry without
/// selecting behavior the VR4300 leaves undefined.
///
/// The execution-facing translation methods retain their loud traps for the
/// undefined cases. Discovery diagnostics use this currency so an unsupported
/// raw PageMask or competing tag match remains evidence instead of unwinding
/// the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstructionTranslationDiagnosticErrorV1 {
    Access(DataAccessError),
    InvalidPageMaskEncoding {
        index: usize,
        page_mask_raw: u32,
    },
    MultipleTlbMatches {
        vaddr: u64,
        first_index: usize,
        second_index: usize,
    },
}

/// Where a TLB entry puts an address, and its EntryLo.C.
struct MappedAddress {
    physical: u32,
    coherency: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddressRoute {
    DirectVirtual(u64),
    DirectPhysical {
        physical: u32,
        /// Architectural uncached flag settled at classification time:
        /// always `true` for `ERL=1` unmapped low 2 GiB (even under `KX=0`
        /// when ignored upper bits match `0b10`), and `VA[61:59] == 2` for
        /// 64-bit Kernel XKPHYS (`KX=1`).
        uncached: bool,
    },
    /// A TLB entry has to match the region and VPN2 of `address`. `extended`
    /// picks the refill vector.
    Mapped {
        address: u64,
        extended: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CpuMode {
    Kernel,
    Supervisor,
    User,
}

/// Typed checked-memory failure shared by generated and interpreted blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataAccessError {
    /// Translation succeeded (or was direct), but fn64 owns no backing/device
    /// path for the resulting address.
    Unbacked {
        vaddr: u64,
    },
    AddressError {
        vaddr: u64,
        access: DataAccessKind,
    },
    Tlb(TlbFault),
}

impl DataAccessError {
    pub const fn is_architectural_exception(self) -> bool {
        matches!(self, Self::AddressError { .. } | Self::Tlb(_))
    }

    /// Convert a checked-memory failure into the arbitrary-PC lane's typed
    /// fault currency while retaining the instruction's precise EPC/BD state.
    pub fn into_cpu_fault_kind(
        self,
        epc: crate::execution::GuestPc,
        branch_delay: bool,
    ) -> crate::execution::CpuFaultKind {
        use crate::execution::{CpuException, CpuFaultKind};

        match self {
            Self::Unbacked { vaddr } => CpuFaultKind::MemoryFault { addr: vaddr },
            Self::AddressError { vaddr, access } => CpuFaultKind::Exception {
                exception: match access {
                    DataAccessKind::Load => CpuException::AddressErrorLoad,
                    DataAccessKind::Store => CpuException::AddressErrorStore,
                },
                epc,
                branch_delay,
                instruction_code: 0,
                bad_vaddr: Some(vaddr),
                coprocessor: None,
            },
            Self::Tlb(fault) => {
                let exception = match (fault.kind, fault.access) {
                    (TlbFaultKind::Refill, DataAccessKind::Load) if fault.extended => {
                        CpuException::XTlbRefillLoad
                    }
                    (TlbFaultKind::Refill, DataAccessKind::Store) if fault.extended => {
                        CpuException::XTlbRefillStore
                    }
                    (TlbFaultKind::Refill, DataAccessKind::Load) => CpuException::TlbRefillLoad,
                    (TlbFaultKind::Refill, DataAccessKind::Store) => CpuException::TlbRefillStore,
                    (TlbFaultKind::Invalid, DataAccessKind::Load) => CpuException::TlbInvalidLoad,
                    (TlbFaultKind::Invalid, DataAccessKind::Store) => CpuException::TlbInvalidStore,
                    (TlbFaultKind::Modified, DataAccessKind::Store) => CpuException::TlbModified,
                    (TlbFaultKind::Modified, DataAccessKind::Load) => {
                        unreachable!("a load cannot raise TLB Modified")
                    }
                };
                CpuFaultKind::Exception {
                    exception,
                    epc,
                    branch_delay,
                    instruction_code: 0,
                    bad_vaddr: Some(fault.vaddr),
                    coprocessor: None,
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum FixedFloatFormat {
    Single,
    Double,
}

impl FixedFloatFormat {
    const fn fraction_bits(self) -> u32 {
        match self {
            Self::Single => 23,
            Self::Double => 52,
        }
    }

    const fn exponent_bias(self) -> u32 {
        match self {
            Self::Single => 127,
            Self::Double => 1023,
        }
    }
}

/// Encode one signed fixed-point integer as IEEE S or D without entering the
/// host floating-point environment. The returned boolean reports discarded
/// nonzero source bits, independently of whether rounding changes the retained
/// significand.
fn encode_fixed_float(value: i64, format: FixedFloatFormat, mode: u8) -> (u64, bool) {
    assert!(mode < 4, "FCSR.RM exceeds two bits");
    if value == 0 {
        return (0, false);
    }

    let negative = value < 0;
    let magnitude = value.unsigned_abs();
    let fraction_bits = format.fraction_bits();
    let mut exponent = 63 - magnitude.leading_zeros();
    let (mut significand, remainder, shift) = if exponent > fraction_bits {
        let shift = exponent - fraction_bits;
        (magnitude >> shift, magnitude & ((1u64 << shift) - 1), shift)
    } else {
        (magnitude << (fraction_bits - exponent), 0, 0)
    };
    let inexact = remainder != 0;
    let increment = if !inexact {
        false
    } else {
        match mode {
            0 => {
                let half = 1u64 << (shift - 1);
                remainder > half || (remainder == half && significand & 1 != 0)
            }
            1 => false,
            2 => !negative,
            3 => negative,
            _ => unreachable!("rounding mode was range-checked"),
        }
    };
    if increment {
        significand += 1;
        if significand == 1u64 << (fraction_bits + 1) {
            significand >>= 1;
            exponent += 1;
        }
    }

    let sign = u64::from(negative)
        << (fraction_bits
            + match format {
                FixedFloatFormat::Single => 8,
                FixedFloatFormat::Double => 11,
            });
    let exponent = u64::from(exponent + format.exponent_bias()) << fraction_bits;
    let fraction = significand & ((1u64 << fraction_bits) - 1);
    (sign | exponent | fraction, inexact)
}

const FPU_CAUSE_I: u8 = 1 << 0;
const FPU_CAUSE_U: u8 = 1 << 1;
const FPU_CAUSE_O: u8 = 1 << 2;

/// Round an unsigned significand after a right shift without consulting the
/// host floating-point environment. `mode` is FCSR.RM and `negative` selects
/// the direction for RP/RM.
fn round_shift_right(value: u64, shift: u32, mode: u8, negative: bool) -> (u64, bool) {
    assert!(mode < 4, "FCSR.RM exceeds two bits");
    if shift == 0 {
        return (value, false);
    }
    let (retained, remainder, half) = if shift < 64 {
        (
            value >> shift,
            value & ((1u64 << shift) - 1),
            Some(1u64 << (shift - 1)),
        )
    } else {
        (0, value, (shift == 64).then_some(1u64 << 63))
    };
    let inexact = remainder != 0;
    let increment = inexact
        && match mode {
            0 => half
                .is_some_and(|half| remainder > half || (remainder == half && retained & 1 != 0)),
            1 => false,
            2 => !negative,
            3 => negative,
            _ => unreachable!("rounding mode was range-checked"),
        };
    (retained + u64::from(increment), inexact)
}

fn overflowed_single(mode: u8, negative: bool, max: u32, infinity: u32) -> u32 {
    match (mode, negative) {
        (0, _) => infinity,
        (1, _) => max,
        (2, false) | (3, true) => infinity,
        (2, true) | (3, false) => max,
        _ => unreachable!("FCSR.RM exceeds two bits"),
    }
}

const COP0_STATUS_FR: u32 = 1 << 26;

/// View-independent contents of the 32 physical COP1 FGRs.
///
/// This is the state-transfer currency for ABI bridges, coroutine ownership,
/// and deterministic evidence. It deliberately does not expose an FR-shaped
/// array: FR is a view selected by the receiving [`RecompContext`]'s Status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicalFgrState([u64; 32]);

impl PhysicalFgrState {
    pub const fn from_words(words: [u64; 32]) -> Self {
        Self(words)
    }

    pub const fn into_words(self) -> [u64; 32] {
        self.0
    }
}

/// The 32 physical COP1 Floating-Point General registers (FGRs).
///
/// Each is 64 bits wide in both modes. FR=1 names all 32 independently. FR=0
/// reaches only the 16 even ones: a doubleword is the whole register, an even
/// single its low word and an odd single its high word. The odd registers keep
/// their contents, unreachable, until FR=1 returns. The VR4300 User's Manual
/// sections 5.2 and 5.3 do not say where FR=0 state lands after a mode switch;
/// n64-systemtest (MIT) `MixedMode` records it, and ares (ISC) `fgr_t` agrees.
///
/// That is the view of moves, loads and stores. FR=0 arithmetic, MOV,
/// conversions and compares never use a high word on its own: `fs` ignores its
/// low index bit, while `ft` and `fd` name the physical register, odd ones
/// included (n64-systemtest `UpperBitsOf32BitOperationHalf`,
/// `HalfMode64BitOperationsWithOddIndex`, `ComparisonInHalfModeWithOddRegisters`;
/// ares `fgr_s`, `fgr_d`).
#[derive(Clone, Debug, Default)]
struct FprFile {
    fgr: [u64; 32],
}

impl FprFile {
    /// The FGR holding single `idx`, and that word's bit offset within it.
    #[inline]
    const fn word_slot(idx: u8, fr: bool) -> (usize, u32) {
        if fr {
            (idx as usize, 0)
        } else {
            ((idx & !1) as usize, (idx as u32 & 1) * 32)
        }
    }

    #[inline]
    fn word(&self, idx: u8, fr: bool) -> u32 {
        let (slot, shift) = Self::word_slot(idx, fr);
        (self.fgr[slot] >> shift) as u32
    }

    #[inline]
    fn set_word(&mut self, idx: u8, bits: u32, fr: bool) {
        let (slot, shift) = Self::word_slot(idx, fr);
        let kept = self.fgr[slot] & !(0xFFFF_FFFF << shift);
        self.fgr[slot] = kept | (u64::from(bits) << shift);
    }

    #[inline]
    fn physical_word(&self, idx: u8) -> u32 {
        self.fgr[idx as usize] as u32
    }

    #[inline]
    fn source_word(&self, fs: u8, fr: bool) -> u32 {
        self.physical_word(if fr { fs } else { fs & !1 })
    }

    #[inline]
    fn doubleword(&self, idx: u8) -> u64 {
        self.fgr[idx as usize]
    }

    #[inline]
    fn set_doubleword(&mut self, idx: u8, bits: u64) {
        self.fgr[idx as usize] = bits;
    }

    fn physical_state(&self) -> PhysicalFgrState {
        PhysicalFgrState::from_words(self.fgr)
    }

    fn replace_physical_state(&mut self, state: PhysicalFgrState) {
        self.fgr = state.into_words();
    }
}
/// A precise COP1 operation requested guest floating-point exception entry.
/// The operation has already updated FCSR.Cause, but has not committed its
/// architectural destination or an enabled exception's sticky Flag bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FpuException;

/// One FCSR Cause/Enable/Flag lane. This is deliberately an enum rather than
/// a bit mask: [`RecompContext::record_fpu_exception`] is valid only for an
/// operation that raises one cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SingleFpuCause {
    Inexact,
    Invalid,
}

impl SingleFpuCause {
    const fn index(self) -> u8 {
        match self {
            Self::Inexact => 0,
            Self::Invalid => 4,
        }
    }
}

/// NEC VR4300 Processor Revision Identifier (COP0 register 15, User's Manual
/// §5.3.12 / ISC ares): implementation `0x0B`, revision `0x22`. Read-only.
pub const VR4300_PRID: u32 = 0x0000_0B22;

/// VR4300 COP0 Config register (register 16, User's Manual §5.3.13 / ISC ares).
/// Fixed read-only bits (`0x7006_6460`: `EC=7`, `IB=0`, `DB=0`, `DC=1`, `IC=1`,
/// `EW=0`, etc.) are always preserved across `MTC0`; only `EP` (27:24), `BE`
/// (15), `CU` (3), and `K0` (2:0) are writable (`0x0F00_800F`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Vr4300ConfigReg(u32);

impl Vr4300ConfigReg {
    const FIXED_BITS: u32 = 0x7006_6460;
    const WRITABLE_MASK: u32 = 0x0F00_800F;
    /// Standard N64 VR4300 post-reset Config (`BE=1`, `K0=3` writeback).
    pub(crate) const DEFAULT_RAW: u32 = Self::FIXED_BITS | 0x0000_8003;

    #[cfg(test)]
    #[inline]
    pub(crate) const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    #[inline]
    pub(crate) const fn from_mtc0(value: u32) -> Self {
        Self(Self::FIXED_BITS | (value & Self::WRITABLE_MASK))
    }

    #[inline]
    pub(crate) const fn raw(self) -> u32 {
        self.0
    }
}

impl Default for Vr4300ConfigReg {
    fn default() -> Self {
        Self(Self::DEFAULT_RAW)
    }
}

/// Pointer-free projection of every future-affecting field owned by one
/// [`RecompContext`].
///
/// The current execution destination and suspended host/coroutine
/// continuation are deliberately absent: neither is owned by
/// `RecompContext`. The bounded indirect-transfer history is also absent
/// because it is diagnostic-only and cannot affect later guest execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecompContextEvidenceSnapshotV1 {
    pub gprs: [u64; 32],
    pub hi: u64,
    pub lo: u64,
    pub physical_fgrs: [u64; 32],
    pub fpu_cond: bool,
    pub fcsr: u32,
    pub ll_bit: bool,
    pub cop0_count: u32,
    pub cop0_compare: u32,
    pub cop0_count_write: Option<u32>,
    pub cop0_compare_write: Option<u32>,
    pub cop0_cond: bool,
    pub cop0_status: u32,
    pub cop0_cause: u32,
    pub cop0_epc: u64,
    pub cop0_error_epc: u64,
    pub cop0_badvaddr: u64,
    pub cop0_context: u64,
    pub cop0_xcontext: u64,
    pub cop0_index: u32,
    pub tlb_entries: [TlbEntryRaw; 32],
    pub cop0_entry_lo0: u32,
    pub cop0_entry_lo1: u32,
    pub cop0_page_mask: u32,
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
    /// [`RecompContext::wide_pc`], if there is one.
    pub wide_pc: Option<u64>,
    pub os_interrupt_mask: u32,
    pub thread_return_pc: Option<u32>,
}

/// See [`RecompContext::before_attempt`].
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy)]
pub struct BeforeAttempt {
    random_phase: u64,
    fcsr: u32,
    link: (u8, u64),
}

/// Compact fingerprint of every `RecompContext` field that affects instruction
/// address translation (TLB table state, `EntryHi` ASID/R, and `Status` mode
/// and `ERL`/`EXL` bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranslationStateTagV1 {
    pub tlb_state_id: u64,
    pub entry_hi_asid_region: u64,
    pub status_mode_bits: u32,
}

/// [`Default`] constructs architecture-only zero state with host experiments
/// disabled. Production execution enters through [`Self::new`], which seals
/// process configuration once; evidence reconstruction must remain immune to
/// ambient environment variables.
#[derive(Clone, Debug, Default)]
pub struct RecompContext {
    /// r[0] is `$zero`; kept in the array for uniform indexing but never
    /// observably nonzero (writes go through [`RecompContext::set_r`], which
    /// drops index 0).
    r: [u64; 32],
    /// The HI result register of MULT/DIV.
    pub hi: u64,
    /// The LO result register of MULT/DIV.
    pub lo: u64,

    /// Physical COP1 FGR state. Accessors select the FR=0 paired or FR=1
    /// independent view from `cop0_status`; no emitter or interpreter arm may
    /// open-code that mapping.
    fpr: FprFile,
    /// The FPU condition flag (FCSR bit 23). Set by the `C.cond.fmt` compares,
    /// tested by `BC1T`/`BC1F`. This is N64Recomp's per-function `c1cs`
    /// promoted to context state (equivalent: a compare always precedes the
    /// branch that reads it, so lifetime is irrelevant to the result).
    pub fpu_cond: bool,
    /// FCSR bits other than condition bit 23, which is kept in `fpu_cond` so
    /// generated branch code can read it directly. VR4300 User's Manual
    /// section 6.3.2.2 defines FS(24), Cause(17:12), Enables(11:7),
    /// Flags(6:2), and RM(1:0); reserved bits read as zero.
    fcsr: u32,
    /// Host-only experiment selection combined with the current FCSR.RM.
    /// Architectural snapshots deliberately exclude this non-guest state.
    rn_finite_fast_selected: bool,
    diagnostic_prior_fcsr: u32,
    rn_finite_fast_active: bool,
    #[cfg(feature = "cop1-fast-receipt")]
    rn_finite_fast_seen: u8,
    #[cfg(feature = "cop1-fast-receipt")]
    rn_finite_fallback_seen: u8,
    /// LLbit: LL and LLD set it, ERET clears it, SC and SCD test it.
    ll_bit: bool,
    /// COP0 register 9, `Count`: the free-running cycle counter that backs
    /// `osGetCount`. It is the one COP0 read a recompiled body legitimately
    /// performs (`MFC0 rt, $9`); the host advances it. Modeled as real state
    /// rather than trapped, unlike the libultra-managed Status/Cause/EPC.
    pub cop0_count: u32,
    /// Half-rate phase imported from the live CPU clock at each execution
    /// boundary. This makes an interior MFC0 Count observe a preceding odd
    /// number of retired CPU cycles without transferring clock ownership.
    cop0_count_phase: u8,
    /// COP0 register 11, `Compare`: the timer-interrupt threshold written via
    /// `MTC0 rt, $11` on the `osSetTimer` path. Stored so the write round-trips;
    /// the interrupt it would schedule is the host's concern.
    pub cop0_compare: u32,
    /// Writes are handed to the live CPU clock authority at the next block
    /// boundary. Options retain same-value writes, which are observable for
    /// Compare because every write acknowledges IP7.
    cop0_count_write: Option<u32>,
    cop0_count_write_anchor: Option<CountWriteAnchor>,
    cop0_compare_write: Option<PendingCompareWrite>,
    /// COP0 condition bit used by BC0*. On VR4300 this reflects Status.CH.
    /// CACHE tag operations are host-modeled, so callers that exercise BC0
    /// explicitly supply the observed condition through this field.
    pub cop0_cond: bool,
    /// COP0 Status (register 12). Privileged libultra entry points are
    /// host-bound, but their typed adapters still need per-OSThread status
    /// state for `__osGetSR`/`__osSetSR` and interrupt-mask round trips.
    pub cop0_status: u32,
    /// COP0 Cause (register 13). The coroutine executor delivers events at
    /// explicit yield points rather than synthesizing CPU exceptions, so the
    /// normal value is zero; keeping the field makes `__osGetCause` an honest
    /// state read instead of a fabricated constant.
    pub cop0_cause: u32,
    /// COP0 EPC (register 14), written on precise exception entry when EXL was
    /// clear. Branch-delay exceptions hold the branch PC, not the delay PC.
    pub cop0_epc: u64,
    /// COP0 ErrorEPC (register 30), selected by ERET while Status.ERL is set.
    pub cop0_error_epc: u64,
    /// COP0 BadVAddr (register 8). The arbitrary-PC lane populates the complete
    /// effective address for instruction-fetch AdEL, aligned-memory AdEL/AdES,
    /// and typed data TLB exceptions.
    pub cop0_badvaddr: u64,
    /// COP0 Context (register 4). TLB exceptions replace BadVPN2 while
    /// retaining the software-owned PTEBase field.
    pub cop0_context: u64,
    /// COP0 XContext (register 20). TLB exceptions replace Region/BadVPN2
    /// while retaining the software-owned 31-bit PTEBase field.
    pub cop0_xcontext: u64,
    /// COP0 TLB registers (Index 0, EntryLo0/1 2/3, PageMask 5, Wired 6,
    /// EntryHi 10). Boot-time unmap-all loops save/clear these; TLBWI/TLBWR
    /// record entries and TLBR/TLBP inspect them. Canonical 32-bit mapped data
    /// accesses translate through the same entries.
    pub cop0_index: u32,
    /// Raw recorded TLB entries (see `tlbwi_record`, `tlbwr_record`,
    /// `tlbr_read`, and `tlbp_probe`).
    pub tlb_entries: Tlb,
    pub cop0_entry_lo0: u32,
    pub cop0_entry_lo1: u32,
    pub cop0_page_mask: u32,
    cop0_wired: u32,
    pub cop0_entry_hi: u64,
    /// Instruction-coupled position in the inclusive Random countdown from 31
    /// to Wired (see [`random_span`]), not yet reduced to its span: it advances at every guest
    /// instruction and is read almost never. Zero denotes Random=31, including
    /// after reset and every Wired write. Keeping the phase rather than a
    /// second writable register makes the lower bound structural.
    cop0_random_phase: u64,
    /// COP0 WatchLo/WatchHi (registers 18/19). Stored round-trip state only:
    /// SDK boot code writes 0 to disarm the watchpoint on the way up, and
    /// nothing in this runtime models the watch exception itself (a set
    /// watchpoint simply never fires).
    pub cop0_watch_lo: u32,
    pub cop0_watch_hi: u32,
    /// COP0 Config (register 16, NEC VR4300 User's Manual §5.3.13 / ISC ares).
    /// Encapsulates the VR4300 fixed read-only bits (`0x7006_6460`) and writable
    /// fields (`0x0F00_800F`, default `0x7006_E463` with BE=1 and K0=3).
    cop0_config: Vr4300ConfigReg,
    /// COP0 TagLo (register 28, NEC VR4300 User's Manual §5.3.15). Stored
    /// round-trip state for boot/cache-init routines (`TagHi` register 29 is
    /// hardwired to zero on VR4300).
    pub cop0_tag_lo: u32,
    /// COP0 LLAddr (register 17): bits 31:4 of the physical address that the
    /// last LL or LLD read. SC and SCD do not look at it.
    cop0_ll_addr: u32,
    /// COP0 PErr (register 26). Only software uses its eight bits.
    cop0_perr: u32,
    /// The last value moved to any COP0 register. The unassigned registers
    /// (7, 21 to 25 and 31) read it back.
    cop0_write_latch: u64,
    /// The one register behind every COP2 register number
    /// (`docs/HARDWARE-AMBIGUITY.md`, entry 38).
    pub cop2_latch: u64,
    /// The whole address of the current instruction, or of the branch in front
    /// of its delay slot, while no [`GuestPc`](crate::GuestPc) names it. The next
    /// exception or transfer takes it.
    pub wide_pc: Option<WidePc>,
    /// Libultra's combined CPU/RCP interrupt mask associated with this
    /// OSThread. CPU gating is mirrored into `cop0_status`; the packed value
    /// is retained so `osSetIntMask` returns this context's prior mask rather
    /// than another coroutine's last hardware setting.
    os_interrupt_mask: u32,
    /// Only JR can return to an installed link. A zero boot $ra leaves
    /// virtual address zero available to the guest fetch resolver.
    thread_return_pc: Option<core::num::NonZeroU32>,
    /// Bounded diagnostic history. It never participates in guest execution,
    /// pack identity, or generation selection.
    ///
    /// Fixed-cap power-of-two ring buffer overwriting the oldest slot in place
    /// on every indirect branch/call once full (O(1), zero shifts). The rare
    /// diagnostic slice accessor rotates at most once when inspected.
    indirect_transfers: IndirectTransferRing,
    /// Run identity prevents an earlier measurement leaking into a later one.
    pub(crate) provenance: crate::run_evidence::Provenance,
    /// Transient return value of the whole-function ABI, propagated through
    /// generated callers until the host takes the exception vector.
    function_exception: Option<crate::GuestPc>,
}

/// Fixed-capacity ring buffer for [`IndirectTransferObservation`].
///
/// Avoids `VecDeque::rotate_left(1)` (which shifts `len - 1` entries when
/// `len < capacity`) by overwriting the oldest slot at `head` in place once
/// `entries.len() == RecompContext::INDIRECT_TRANSFER_HISTORY_LIMIT`.
#[derive(Clone, Debug, Default)]
pub(super) struct IndirectTransferRing {
    entries: Vec<IndirectTransferObservation>,
    head: usize,
}

struct IndirectTransferIter<'a> {
    first: std::slice::Iter<'a, IndirectTransferObservation>,
    second: std::slice::Iter<'a, IndirectTransferObservation>,
}

impl<'a> Iterator for IndirectTransferIter<'a> {
    type Item = &'a IndirectTransferObservation;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.first.next().or_else(|| self.second.next())
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.first.len() + self.second.len();
        (len, Some(len))
    }
}

impl DoubleEndedIterator for IndirectTransferIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.second.next_back().or_else(|| self.first.next_back())
    }
}

impl ExactSizeIterator for IndirectTransferIter<'_> {
    #[inline]
    fn len(&self) -> usize {
        self.first.len() + self.second.len()
    }
}

impl IndirectTransferRing {
    const LIMIT: usize = RecompContext::INDIRECT_TRANSFER_HISTORY_LIMIT;

    #[inline]
    fn iter(&self) -> IndirectTransferIter<'_> {
        let (older, newer) = self.entries.split_at(self.head);
        IndirectTransferIter {
            first: newer.iter(),
            second: older.iter(),
        }
    }

    fn make_contiguous(&mut self) -> &[IndirectTransferObservation] {
        if self.head != 0 {
            self.entries.rotate_left(self.head);
            self.head = 0;
        }
        &self.entries
    }
}

const _: () = assert!(IndirectTransferRing::LIMIT.is_power_of_two());

/// How many values Random takes. It counts down from 31 to Wired, and passes
/// from 0 to 63 on the way to a Wired above 31.
const fn random_span(wired: u32) -> u32 {
    if wired < 32 {
        32 - wired
    } else {
        96 - wired
    }
}

/// Stop at a TLB state for which the VR4300 has no defined translation.
fn trap_undefined_translation<T>(
    translated: Result<T, InstructionTranslationDiagnosticErrorV1>,
) -> Result<T, DataAccessError> {
    match translated {
        Ok(translated) => Ok(translated),
        Err(InstructionTranslationDiagnosticErrorV1::Access(error)) => Err(error),
        Err(InstructionTranslationDiagnosticErrorV1::InvalidPageMaskEncoding {
            index,
            page_mask_raw,
        }) => trap_unsupported(format!(
            "TLB entry {index} has unsupported VR4300 PageMask {page_mask_raw:#010x}"
        )),
        Err(InstructionTranslationDiagnosticErrorV1::MultipleTlbMatches { vaddr, .. }) => {
            trap_unsupported(format!(
                "translation for {vaddr:#018x} matched multiple TLB entries; VR4300 behavior is undefined"
            ))
        }
    }
}

impl RecompContext {
    const INDIRECT_TRANSFER_HISTORY_LIMIT: usize = 64;

    /// A fresh context with all registers zeroed.
    pub fn new() -> Self {
        let selected = crate::fpu::experimental_rn_finite_enabled();
        RecompContext {
            rn_finite_fast_selected: selected,
            rn_finite_fast_active: selected,
            ..RecompContext::default()
        }
    }

    /// A generated whole-function call must return through its callers before
    /// the host can dispatch the vector. EXL alone cannot identify a new fault.
    #[inline]
    pub fn function_exception_pending(&self) -> bool {
        self.function_exception.is_some()
    }

    /// Consume the vector on return from the outermost generated function.
    pub fn take_function_exception(&mut self) -> Option<crate::GuestPc> {
        self.function_exception.take()
    }

    /// Enter a disabled or misaligned COP1 transfer's exception (manual §6.3).
    #[cold]
    pub fn enter_cop1_transfer_fault(
        &mut self,
        epc: u32,
        branch_delay: bool,
        vaddr: u64,
        access: DataAccessKind,
    ) {
        let epc = crate::GuestPc::new(epc);
        let kind = if self.cop0_status & (1 << 29) == 0 {
            crate::CpuFaultKind::Exception {
                exception: crate::CpuException::CoprocessorUnusable,
                epc,
                branch_delay,
                instruction_code: 0,
                bad_vaddr: None,
                coprocessor: Some(1),
            }
        } else {
            DataAccessError::AddressError { vaddr, access }.into_cpu_fault_kind(epc, branch_delay)
        };
        self.function_exception = kind.enter_exception(self);
    }

    /// Capture every future-affecting CPU field owned by this context.
    ///
    /// This does not claim to capture the execution destination or a native
    /// coroutine/host continuation; those live above `RecompContext` and must
    /// be paired with this projection by their respective owners.
    pub fn evidence_snapshot_v1(&self) -> RecompContextEvidenceSnapshotV1 {
        RecompContextEvidenceSnapshotV1 {
            gprs: self.r,
            hi: self.hi,
            lo: self.lo,
            physical_fgrs: self.fpr.physical_state().into_words(),
            fpu_cond: self.fpu_cond,
            fcsr: self.fcsr,
            ll_bit: self.ll_bit,
            cop0_count: self.cop0_count,
            cop0_compare: self.cop0_compare,
            cop0_count_write: self.cop0_count_write,
            cop0_compare_write: self.cop0_compare_write.map(|pending| pending.write.value),
            cop0_cond: self.cop0_cond,
            cop0_status: self.cop0_status,
            cop0_cause: self.cop0_cause,
            cop0_epc: self.cop0_epc,
            cop0_error_epc: self.cop0_error_epc,
            cop0_badvaddr: self.cop0_badvaddr,
            cop0_context: self.cop0_context,
            cop0_xcontext: self.cop0_xcontext,
            cop0_index: self.cop0_index,
            tlb_entries: *self.tlb_entries,
            cop0_entry_lo0: self.cop0_entry_lo0,
            cop0_entry_lo1: self.cop0_entry_lo1,
            cop0_page_mask: self.cop0_page_mask,
            cop0_wired: self.cop0_wired,
            cop0_entry_hi: self.cop0_entry_hi,
            cop0_random_phase: self.reduced_cop0_random_phase(),
            cop0_watch_lo: self.cop0_watch_lo,
            cop0_watch_hi: self.cop0_watch_hi,
            cop0_config: self.cop0_config.raw(),
            cop0_tag_lo: self.cop0_tag_lo,
            cop0_ll_addr: self.cop0_ll_addr,
            cop0_perr: self.cop0_perr,
            cop0_write_latch: self.cop0_write_latch,
            cop2_latch: self.cop2_latch,
            wide_pc: self.wide_pc.map(WidePc::get),
            os_interrupt_mask: self.os_interrupt_mask,
            thread_return_pc: self.thread_return_pc.map(core::num::NonZeroU32::get),
        }
    }

    /// Reset per-dispatch C-runner tracking before a static catalog slice so
    /// [`Self::last_run_used_c_runner`] reports true only when every generated
    /// turn executed during that dispatch used a C-shard runner.
    #[inline]
    pub fn begin_dispatch_c_runner_tracking(&mut self) {
        self.provenance.dispatch_any_c_runner = false;
        self.provenance.dispatch_non_c_runner = false;
    }

    #[inline]
    pub fn last_run_used_c_runner(&self) -> bool {
        self.provenance.dispatch_any_c_runner && !self.provenance.dispatch_non_c_runner
    }

    #[inline]
    pub(crate) fn kseg0_cached(&self) -> bool {
        (self.cop0_config.raw() & 0b111) != 2
    }

    /// Whether [`Self::restore_evidence_snapshot_v1`] accepts `snapshot`:
    /// Wired and Random must be in the range every live context keeps.
    pub fn accepts_evidence_snapshot_v1(snapshot: &RecompContextEvidenceSnapshotV1) -> bool {
        snapshot.cop0_wired < 64
            && snapshot.cop0_random_phase < random_span(snapshot.cop0_wired)
            && snapshot
                .wide_pc
                .is_none_or(|address| WidePc::new(address).is_some())
    }

    /// Replace every field [`Self::evidence_snapshot_v1`] captures, keeping
    /// host experiment selection and diagnostic history.
    pub fn restore_evidence_snapshot_v1(&mut self, snapshot: &RecompContextEvidenceSnapshotV1) {
        assert!(Self::accepts_evidence_snapshot_v1(snapshot));
        self.function_exception = None;
        let RecompContextEvidenceSnapshotV1 {
            gprs,
            hi,
            lo,
            physical_fgrs,
            fpu_cond,
            fcsr,
            ll_bit,
            cop0_count,
            cop0_compare,
            cop0_count_write,
            cop0_compare_write,
            cop0_cond,
            cop0_status,
            cop0_cause,
            cop0_epc,
            cop0_error_epc,
            cop0_badvaddr,
            cop0_context,
            cop0_xcontext,
            cop0_index,
            tlb_entries,
            cop0_entry_lo0,
            cop0_entry_lo1,
            cop0_page_mask,
            cop0_wired,
            cop0_entry_hi,
            cop0_random_phase,
            cop0_watch_lo,
            cop0_watch_hi,
            cop0_config,
            cop0_tag_lo,
            cop0_ll_addr,
            cop0_perr,
            cop0_write_latch,
            cop2_latch,
            wide_pc,
            os_interrupt_mask,
            thread_return_pc,
        } = *snapshot;
        self.set_gprs(gprs);
        self.hi = hi;
        self.lo = lo;
        self.fpr.replace_physical_state(PhysicalFgrState::from_words(physical_fgrs));
        self.fpu_cond = fpu_cond;
        self.fcsr = fcsr;
        self.rn_finite_fast_active = self.rn_finite_fast_selected && fcsr & 3 == 0;
        self.ll_bit = ll_bit;
        self.cop0_count = cop0_count;
        self.cop0_compare = cop0_compare;
        self.cop0_count_write = cop0_count_write;
        self.cop0_count_write_anchor = None;
        // A snapshot leaves out how far into its slice the write is.
        self.cop0_compare_write = cop0_compare_write.map(PendingCompareWrite::at_boundary);
        self.cop0_cond = cop0_cond;
        self.cop0_status = cop0_status;
        self.cop0_cause = cop0_cause;
        self.cop0_epc = cop0_epc;
        self.cop0_error_epc = cop0_error_epc;
        self.cop0_badvaddr = cop0_badvaddr;
        self.cop0_context = cop0_context;
        self.cop0_xcontext = cop0_xcontext;
        self.cop0_index = cop0_index;
        self.tlb_entries.replace(tlb_entries);
        self.cop0_entry_lo0 = cop0_entry_lo0;
        self.cop0_entry_lo1 = cop0_entry_lo1;
        self.cop0_page_mask = cop0_page_mask;
        self.cop0_wired = cop0_wired;
        self.cop0_entry_hi = cop0_entry_hi;
        self.cop0_random_phase = u64::from(cop0_random_phase);
        self.cop0_watch_lo = cop0_watch_lo;
        self.cop0_watch_hi = cop0_watch_hi;
        self.cop0_config = Vr4300ConfigReg::from_mtc0(cop0_config);
        self.cop0_tag_lo = cop0_tag_lo;
        self.cop0_ll_addr = cop0_ll_addr;
        self.cop0_perr = cop0_perr;
        self.cop0_write_latch = cop0_write_latch;
        self.cop2_latch = cop2_latch;
        self.wide_pc = wide_pc.map(|address| {
            WidePc::new(address).expect("a snapshot holds no wide PC that GuestPc names")
        });
        self.os_interrupt_mask = os_interrupt_mask;
        self.thread_return_pc = thread_return_pc.and_then(core::num::NonZeroU32::new);
    }

    /// Reconstruct the architectural CPU state observed at the
    /// IPL3-to-header-entry handoff.
    ///
    /// This intentionally does not touch host-only OSThread state, the return
    /// sentinel, or a set LLbit. IPL3 precedes libultra thread
    /// ownership, and the debugger wire has no authority to manufacture those
    /// runtime concepts.
    pub fn restore_boot_context(
        &mut self,
        boot: &crate::boot::BootContext,
    ) -> Result<(), crate::boot::BootContextError> {
        boot.validate()?;

        self.function_exception = None;
        self.set_gprs(boot.gprs);
        self.hi = boot.hi;
        self.lo = boot.lo;

        // Schema v1 records only the low word of Context, EPC and ErrorEPC.
        let sign_extended = |word: u64| word as i32 as i64 as u64;
        let cp0 = &boot.cp0.registers;
        self.cop0_index = cp0[0] as u32;
        self.cop0_entry_lo0 = cp0[2] as u32;
        self.cop0_entry_lo1 = cp0[3] as u32;
        self.cop0_context = sign_extended(cp0[4]);
        self.cop0_page_mask = cp0[5] as u32;
        self.cop0_wired = cp0[6] as u32;
        self.cop0_random_phase = 31 - u64::from(cp0[1] as u32);
        self.cop0_badvaddr = cp0[8];
        self.cop0_count = cp0[9] as u32;
        self.cop0_entry_hi = cp0[10];
        self.cop0_compare = cp0[11] as u32;
        self.cop0_status = cp0[12] as u32;
        self.cop0_cause = cp0[13] as u32;
        self.cop0_epc = sign_extended(cp0[14]);
        self.cop0_cond = self.cop0_status & (1 << 18) != 0;
        if cp0[16] != 0 {
            self.cop0_config = Vr4300ConfigReg::from_mtc0(cp0[16] as u32);
        } else {
            self.cop0_config = Vr4300ConfigReg::default();
        }
        self.cop0_watch_lo = cp0[18] as u32;
        self.cop0_watch_hi = cp0[19] as u32;
        self.cop0_xcontext = cp0[20];
        self.cop0_ll_addr = cp0[17] as u32;
        self.cop0_perr = cp0[26] as u32;
        self.cop0_tag_lo = cp0[28] as u32;
        self.cop0_write_latch = 0;
        self.cop2_latch = 0;
        self.wide_pc = None;
        self.cop0_error_epc = sign_extended(cp0[30]);
        self.cop0_count_write = None;
        self.cop0_count_write_anchor = None;
        self.cop0_compare_write = None;
        self.ll_bit = false;
        Ok(())
    }

    /// Compare the live architectural state with a captured boot handoff.
    ///
    /// Callers use this at the generated runner's first-entry boundary. The
    /// complete mismatch set is returned so a failed black-box comparison
    /// identifies every divergent field without rerunning private input.
    pub fn boot_context_state_mismatches(
        &self,
        boot: &crate::boot::BootContext,
    ) -> Result<Vec<crate::boot::BootContextStateMismatch>, crate::boot::BootContextError> {
        use crate::boot::{BootContextStateField as Field, BootContextStateMismatch as Mismatch};

        boot.validate()?;
        let mut mismatches = Vec::new();
        let mut compare = |field, expected, actual| {
            if expected != actual {
                mismatches.push(Mismatch {
                    field,
                    expected,
                    actual,
                });
            }
        };
        for register in 0..32u8 {
            compare(
                Field::Gpr(register),
                boot.gprs[register as usize],
                self.r(register),
            );
        }
        compare(Field::Hi, boot.hi, self.hi);
        compare(Field::Lo, boot.lo, self.lo);

        let cp0 = &boot.cp0.registers;
        for (register, actual) in [
            (0, u64::from(self.cop0_index)),
            (1, u64::from(self.cop0_random())),
            (2, u64::from(self.cop0_entry_lo0)),
            (3, u64::from(self.cop0_entry_lo1)),
            (4, u64::from(self.cop0_context as u32)),
            (5, u64::from(self.cop0_page_mask)),
            (6, u64::from(self.cop0_wired)),
            (8, self.cop0_badvaddr),
            (9, u64::from(self.cop0_count)),
            (10, self.cop0_entry_hi),
            (11, u64::from(self.cop0_compare)),
            (12, u64::from(self.cop0_status)),
            (13, u64::from(self.cop0_cause)),
            (14, u64::from(self.cop0_epc as u32)),
            (18, u64::from(self.cop0_watch_lo)),
            (19, u64::from(self.cop0_watch_hi)),
            (20, self.cop0_xcontext),
            (30, u64::from(self.cop0_error_epc as u32)),
        ] {
            compare(Field::Cop0(register), cp0[register as usize], actual);
        }
        Ok(mismatches)
    }

    pub fn set_thread_return_pc(&mut self, pc: Option<u32>) {
        self.thread_return_pc = pc.and_then(core::num::NonZeroU32::new);
    }

    pub fn is_thread_return(&self, pc: u32) -> bool {
        self.thread_return_pc.is_some_and(|link| link.get() == pc)
    }

    pub fn os_interrupt_mask(&self) -> u32 {
        self.os_interrupt_mask
    }

    pub fn replace_os_interrupt_mask(&mut self, mask: u32) -> u32 {
        std::mem::replace(&mut self.os_interrupt_mask, mask)
    }

    /// Refresh the block-local view from the live CPU clock without
    /// fabricating an architectural MTC0 write.
    pub fn synchronize_cop0_timing(&mut self, count: u32, count_phase: u8, compare: u32) {
        assert!(
            count_phase <= 1,
            "CP0 Count half-rate phase must be zero or one"
        );
        self.cop0_count = count;
        self.cop0_count_phase = count_phase;
        self.cop0_count_write_anchor = None;
        self.cop0_compare = compare;
    }

    /// Drain MTC0 Count/Compare writes for the live CPU clock authority.
    pub fn take_cop0_timing_writes(&mut self) -> (Option<u32>, Option<CompareWrite>) {
        self.cop0_count_write_anchor = None;
        let count = self.cop0_count_write.take();
        let compare = self
            .cop0_compare_write
            .take()
            .map(|pending| pending.resolve());
        (count, compare)
    }

    /// Pure read-only check whether pending MTC0 Count or Compare writes have
    /// not yet been consumed into the executor.
    pub const fn has_pending_cop0_timing_writes(&self) -> (bool, bool) {
        (
            self.cop0_count_write.is_some() || self.cop0_count_write_anchor.is_some(),
            self.cop0_compare_write.is_some(),
        )
    }

    /// Drain MTC0 Count/Compare writes together with the cycle offset inside
    /// the open slice where Count was written.
    pub fn take_cop0_timing_writes_with_cycles(
        &mut self,
    ) -> (Option<CompareWrite>, Option<CompareWrite>) {
        let cycles = self
            .cop0_count_write_anchor
            .take()
            .map_or(0, |anchor| anchor.slice_cycles);
        let count = self
            .cop0_count_write
            .take()
            .map(|value| CompareWrite { value, cycles });
        let compare = self
            .cop0_compare_write
            .take()
            .map(|pending| pending.resolve());
        (count, compare)
    }

    /// Account for the fetch and static CPU stalls up to and including the
    /// MTC0 Count booked at the end of the turn that wrote Count, without
    /// swallowing mid-turn device MMIO stalls, post-write native CPU stalls,
    /// or stalls from later turns in the slice.
    #[inline]
    pub fn settle_count_write_turn(&mut self) {
        if let Some(anchor) = &mut self.cop0_count_write_anchor {
            if !anchor.settled {
                let turn_cpu_stalls = anchor.pre_write_cpu_stalls.unwrap_or_else(|| {
                    host::cpu_stall_cycles().saturating_sub(anchor.cpu_stalls_at_write)
                });
                anchor.slice_cycles = anchor.slice_cycles.wrapping_add(turn_cpu_stalls);
                anchor.settled = true;
                if let Some(pending) = &mut self.cop0_compare_write {
                    if pending.after_unsettled_count {
                        pending.write.cycles = pending.write.cycles.wrapping_add(turn_cpu_stalls);
                        pending.after_unsettled_count = false;
                    }
                }
            }
        }
    }

    /// Read GPR `idx` as a full 64-bit value. `$zero` reads 0.
    #[inline]
    pub fn r(&self, idx: u8) -> u64 {
        self.r[idx as usize]
    }

    /// Read GPR `idx` as a signed 32-bit value (the low word).
    #[inline]
    pub fn r_s32(&self, idx: u8) -> i32 {
        self.r[idx as usize] as u32 as i32
    }

    /// Read GPR `idx` as an unsigned 32-bit value (the low word).
    #[inline]
    pub fn r_u32(&self, idx: u8) -> u32 {
        self.r[idx as usize] as u32
    }

    /// Read GPR `idx` as a signed 64-bit value. This is the `SIGNED(reg)` /
    /// `ToS64` operand of the C oracle — MIPS III compares (SLT/SLTI, and the
    /// single-operand branches) operate on the full 64-bit register.
    #[inline]
    pub fn r_s64(&self, idx: u8) -> i64 {
        self.r[idx as usize] as i64
    }

    /// Read GPR `idx` as an unsigned 64-bit value (`ToU64`, for SLTU/SLTIU).
    #[inline]
    pub fn r_u64(&self, idx: u8) -> u64 {
        self.r[idx as usize]
    }

    /// Write a raw 64-bit value into GPR `idx`. Writes to `$zero` are dropped,
    /// upholding the hardwired-zero contract.
    #[inline]
    pub fn set_r(&mut self, idx: u8, val: u64) {
        if idx != 0 {
            self.r[idx as usize] = val;
        }
    }

    pub(crate) fn count_is_settled(&self) -> bool {
        self.cop0_count_write_anchor
            .as_ref()
            .is_none_or(|anchor| anchor.settled)
    }

    /// The C operation borrows only writable GPRs. Register zero is never exposed.
    pub(crate) fn writable_gprs(&mut self) -> &mut [u64; 31] {
        (&mut self.r[1..]).try_into().unwrap()
    }

    /// Snapshot all architectural GPRs for the audited rs/C ABI adapter.
    /// The returned copy preserves `$zero == 0` without exposing the backing
    /// array for unchecked mutation.
    pub fn gprs(&self) -> [u64; 32] {
        self.r
    }

    /// Restore a GPR snapshot after an fn64 host shim returns. `$zero` is
    /// forced back to zero even if a foreign ABI context contained garbage.
    pub fn set_gprs(&mut self, mut regs: [u64; 32]) {
        regs[0] = 0;
        self.r = regs;
    }

    /// Retain an issued `jr`/`jalr` at the last point before its destination
    /// enters the active-generation resolver.
    pub fn record_indirect_transfer(
        &mut self,
        source_bank: u64,
        source_pc: u32,
        source_register: u8,
        target_pc: u32,
        link_pc: Option<u32>,
    ) {
        self.provenance.indirect =
            if (link_pc.is_none() && self.is_thread_return(target_pc)) || target_pc & 3 != 0 {
                None
            } else {
                crate::run_evidence::issued(target_pc)
            };
        if self.indirect_transfers.entries.len() < IndirectTransferRing::LIMIT {
            if self.indirect_transfers.entries.is_empty() {
                self.indirect_transfers
                    .entries
                    .reserve_exact(IndirectTransferRing::LIMIT);
            }
            self.indirect_transfers.entries.push(IndirectTransferObservation {
                source_bank,
                source_pc,
                source_register,
                target_pc,
                link_pc,
                gprs: self.r,
                hi: self.hi,
                lo: self.lo,
                cop0_status: self.cop0_status,
                cop0_cause: self.cop0_cause,
                cop0_epc: self.cop0_epc as u32,
            });
            return;
        }
        let head = self.indirect_transfers.head;
        let slot = &mut self.indirect_transfers.entries[head];
        slot.source_bank = source_bank;
        slot.source_pc = source_pc;
        slot.source_register = source_register;
        slot.target_pc = target_pc;
        slot.link_pc = link_pc;
        slot.gprs = self.r;
        slot.hi = self.hi;
        slot.lo = self.lo;
        slot.cop0_status = self.cop0_status;
        slot.cop0_cause = self.cop0_cause;
        slot.cop0_epc = self.cop0_epc as u32;
        self.indirect_transfers.head = (head + 1) & (IndirectTransferRing::LIMIT - 1);
    }

    /// [`Self::indirect_transfer_observations`] for a reader that must leave
    /// the context alone.
    pub fn recent_indirect_transfers(
        &self,
    ) -> impl DoubleEndedIterator<Item = &IndirectTransferObservation> + ExactSizeIterator {
        self.indirect_transfers.iter()
    }

    /// Exact retained order, oldest to newest.
    ///
    /// `&mut self`: the ring buffer is not contiguous once it has wrapped, so
    /// producing a real `&[T]` rotates it in place here on this rare
    /// diagnostic read rather than on every push in
    /// [`Self::record_indirect_transfer`].
    pub fn indirect_transfer_observations(&mut self) -> &[IndirectTransferObservation] {
        self.indirect_transfers.make_contiguous()
    }

    /// Write a 32-bit result into GPR `idx`, sign-extending into the 64-bit
    /// register (the universal MIPS III rule for 32-bit ops: the result's
    /// bit 31 fills bits 63..32). This is the typed replacement for the C
    /// `S32(...)`/`ADD32(...)` casts.
    #[inline]
    pub fn set_r32(&mut self, idx: u8, val: i32) {
        self.set_r(idx, val as i64 as u64);
    }

    /// Read FCR0/FCR31. The VR4300 implements only those two control
    /// registers (User's Manual section 6.3.2); reserved FCR reads remain a
    /// loud, unverified host boundary.
    #[inline]
    pub fn read_fcr(&self, idx: u8) -> u32 {
        match idx {
            // Implementation 0x0A, revision 0. The manual prints 0x0B
            // (docs/HARDWARE-AMBIGUITY.md, entry 43).
            0 => 0x0000_0A00,
            31 => (self.fcsr & !(1 << 23)) | ((self.fpu_cond as u32) << 23),
            _ => trap_unsupported(format!("reserved COP1 control register FCR{idx}")),
        }
    }

    /// Write FCR31, without its reserved bits. FCR0 is read-only, and a write to
    /// a reserved register has no effect (`docs/HARDWARE-AMBIGUITY.md`, entry 36).
    #[inline]
    pub fn write_fcr(&mut self, idx: u8, value: u32) {
        if idx != 31 {
            return;
        }
        self.diagnostic_prior_fcsr = self.read_fcr(31);
        const WRITABLE: u32 = (1 << 24) | (1 << 23) | 0x0003_FFFF;
        self.fpu_cond = value & (1 << 23) != 0;
        self.fcsr = value & WRITABLE & !(1 << 23);
        self.rn_finite_fast_active = self.rn_finite_fast_selected && self.fcsr & 3 == 0;
    }

    #[inline]
    pub(crate) fn save_fpu_trap_state(&self) -> (u32, u32, bool) {
        (self.fcsr, self.diagnostic_prior_fcsr, self.fpu_cond)
    }

    #[inline]
    pub(crate) fn restore_fpu_trap_state(&mut self, (fcsr, prior, cond): (u32, u32, bool)) {
        self.fcsr = fcsr;
        self.diagnostic_prior_fcsr = prior;
        self.fpu_cond = cond;
        self.rn_finite_fast_active = self.rn_finite_fast_selected && self.fcsr & 3 == 0;
    }

    /// Diagnostic only. The fault handler reads this before another COP1 operation.
    pub fn fcsr_before_exception(&self) -> u32 {
        self.diagnostic_prior_fcsr
    }

    /// Whether the current FCSR value demands a precise floating-point
    /// exception. VR4300 User's Manual section 6.3.2.2 specifies that Cause.E is
    /// always enabled and each IEEE Cause bit traps when its matching Enable
    /// bit is set. CTC1 writes FCSR before this condition is observed.
    #[inline]
    pub fn fcsr_exception_pending(&self) -> bool {
        const CAUSE_E: u32 = 1 << 17;
        let ieee_causes = (self.fcsr >> 12) & 0x1f;
        let enables = (self.fcsr >> 7) & 0x1f;
        self.fcsr & CAUSE_E != 0 || ieee_causes & enables != 0
    }

    /// Set LLbit and record the address in LLAddr, after an LL or LLD from
    /// `vaddr` that succeeded. LLAddr is for diagnostics only (VR4300 User's
    /// Manual, "Load Linked Address (LLAddr) Register").
    #[inline]
    pub fn load_linked(&mut self, vaddr: u64) {
        self.ll_bit = true;
        let Some(physical) = self.translate_load_address_diagnostic_v1(vaddr) else {
            trap_unsupported(format!(
                "LL read {vaddr:#018x}, which has no physical address for LLAddr"
            ));
        };
        self.cop0_ll_addr = physical >> 4;
    }

    /// Whether an SC or SCD stores. Neither changes LLbit, and the address does
    /// not matter (`docs/HARDWARE-AMBIGUITY.md`, entry 44).
    #[inline]
    pub fn ll_bit(&self) -> bool {
        self.ll_bit
    }

    /// Apply the VR4300 ERET state transition and return its virtual target.
    /// User's Manual section 6.3 specifies ErrorEPC/ERL precedence over
    /// EPC/EXL and clearing the architectural LLbit on exception return.
    /// The target is the register's low word. If that does not name the address,
    /// [`Self::wide_pc`] does, and the caller leaves with
    /// [`BlockExit::WideTransfer`](crate::BlockExit::WideTransfer).
    #[inline]
    pub fn exception_return_pc(&mut self) -> u32 {
        crate::cpi::flush_predecessor();
        const STATUS_EXL: u32 = 1 << 1;
        const STATUS_ERL: u32 = 1 << 2;

        self.ll_bit = false;
        let target = if self.cop0_status & STATUS_ERL != 0 {
            self.provenance.abandon_interrupt();
            self.cop0_status &= !STATUS_ERL;
            self.note_interrupt_window();
            self.cop0_error_epc
        } else {
            if self.cop0_status & STATUS_EXL != 0 {
                self.provenance.return_to_epc(self.cop0_epc as u32);
            }
            self.cop0_status &= !STATUS_EXL;
            self.note_interrupt_window();
            self.cop0_epc
        };
        self.wide_pc = WidePc::new(target);
        let target = target as u32;
        notify_exception_return(self, target);
        target
    }

    /// Whether Status admits an interrupt already latched in Cause.IP: IE set,
    /// EXL and ERL clear, and `Status.IM & Cause.IP` nonempty (VR4300 User's
    /// Manual 6.3).
    #[inline]
    pub fn latched_interrupt_deliverable(&self) -> bool {
        const STATUS_IE: u32 = 1;
        const STATUS_EXL_ERL: u32 = 0b110;
        const IP_MASK: u32 = 0xFF << 8;
        self.cop0_status & STATUS_IE != 0
            && self.cop0_status & STATUS_EXL_ERL == 0
            && self.cop0_status & self.cop0_cause & IP_MASK != 0
    }

    /// Whether Status admits the live RCP line on IP2, which the context's
    /// Cause copy may not show yet: IE set, EXL and ERL clear, IM2 set and
    /// the host's line probe high.
    #[inline]
    fn live_rcp_interrupt_deliverable(&self) -> bool {
        const STATUS_IE: u32 = 1;
        const STATUS_EXL_ERL: u32 = 0b110;
        let im2 = crate::execution::CpuInterruptLine::RCP.cause_bit();
        self.cop0_status & STATUS_IE != 0
            && self.cop0_status & STATUS_EXL_ERL == 0
            && self.cop0_status & im2 != 0
            && rcp_interrupt_line_level()
    }

    /// Whether an RCP or timer interrupt could switch threads at this point:
    /// IE set, EXL and ERL clear, and IM2 or IM7 set. libultra switches a
    /// running thread only from one of those interrupts or an explicit OS call
    /// (Programming Manual 6.2, 7.5).
    #[inline]
    pub fn thread_switch_admissible(&self) -> bool {
        crate::execution::CpuInterruptLine::RCP.enabled_by_status(self)
            || crate::execution::CpuInterruptLine::TIMER.enabled_by_status(self)
    }

    /// Everything a word that raises, or a branch whose slot raises, may have
    /// changed before it did. `link` is the register the branch writes.
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline]
    pub fn before_attempt(&self, link: u8) -> BeforeAttempt {
        BeforeAttempt {
            random_phase: self.cop0_random_phase,
            fcsr: self.fcsr,
            link: (link, self.r(link)),
        }
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    pub(crate) fn undo_attempt(&mut self, before: BeforeAttempt) {
        self.cop0_random_phase = before.random_phase;
        self.fcsr = before.fcsr;
        self.set_r(before.link.0, before.link.1);
    }

    /// FCSR as it is held, without the condition bit. For a word that may have to
    /// put it back.
    #[inline]
    pub fn held_fcsr(&self) -> u32 {
        self.fcsr
    }

    pub(crate) fn restore_held_fcsr(&mut self, fcsr: u32) {
        self.fcsr = fcsr;
    }

    /// A Status/Cause write or ERET that opens the gate on a latched interrupt,
    /// on the live RCP line, or on a HostKernel thread switch held while the
    /// thread had both lines masked, asks the running slice to return at the
    /// next instruction boundary.
    #[inline]
    fn note_interrupt_window(&self) {
        if self.latched_interrupt_deliverable()
            || self.live_rcp_interrupt_deliverable()
            || (self.thread_switch_admissible() && thread_switch_held())
        {
            request_interrupt_window_boundary();
        }
    }

    /// The TLB entry that TLBWI and TLBWR make of the staged registers. Each pair
    /// of PageMask bits takes the value of its upper bit, the entry has one
    /// Global bit, and the VPN bits under the mask are zero.
    /// `docs/HARDWARE-AMBIGUITY.md`, entry 28.
    fn staged_tlb_entry(&self) -> TlbEntryRaw {
        const UPPER_OF_EACH_PAIR: u32 = 0x0155_4000;
        const GLOBAL: u32 = 1;
        const STORED_ENTRY_LO: u32 = 0x03ff_fffe;

        let upper = self.cop0_page_mask & UPPER_OF_EACH_PAIR;
        let page_mask = upper | upper >> 1;
        let global = self.cop0_entry_lo0 & self.cop0_entry_lo1 & GLOBAL;
        let stored = |entry_lo: u32| entry_lo & STORED_ENTRY_LO | global;
        TlbEntryRaw {
            page_mask,
            entry_hi: self.cop0_entry_hi & !u64::from(page_mask),
            entry_lo0: stored(self.cop0_entry_lo0),
            entry_lo1: stored(self.cop0_entry_lo1),
        }
    }

    /// `tlbwi`: record the indexed entry from the staged COP0 TLB registers.
    pub fn tlbwi_record(&mut self) {
        let index = (self.cop0_index & 31) as usize;
        self.tlb_entries.write(index, self.staged_tlb_entry());
    }

    /// Compact tag capturing every piece of CPU translation state read by
    /// instruction-address translation (`tlb_entries`, `EntryHi` ASID/R, and
    /// `Status` EXL/ERL/KSU/UX/SX/KX). Any TLB write, shared-TLB replacement,
    /// ASID change, or Status mode/ERL transition changes this tag.
    #[inline]
    pub fn translation_state_tag(&self) -> TranslationStateTagV1 {
        const ENTRY_HI_TAG_MASK: u64 = 0xc000_0000_0000_00ff;
        const STATUS_TAG_MASK: u32 =
            (1 << 1) | (1 << 2) | (0b11 << 3) | (1 << 5) | (1 << 6) | (1 << 7);
        TranslationStateTagV1 {
            tlb_state_id: self.tlb_entries.state_id(),
            entry_hi_asid_region: self.cop0_entry_hi & ENTRY_HI_TAG_MASK,
            status_mode_bits: self.cop0_status & STATUS_TAG_MASK,
        }
    }

    /// Install the unique invalid 4 KiB entry layout established before
    /// libultra starts application OSThreads (`osUnmapTLBAll` / `K0BASE`).
    ///
    /// Zeroing all raw entries creates 32 matching VPN2/ASID entries at address
    /// zero, and parking them at `(index << 13)` in KUSEG collides whenever a
    /// guest maps a `>= 16 KiB` TLB page at `0x0000_0000`. Parking distinct
    /// invalid entries in unmapped KSEG0 (`0xffff_ffff_8000_0000 | (index << 13)`)
    /// matches libultra `K0BASE`, yields `TlbFaultKind::Refill` on unmapped
    /// KUSEG/KSEG2 accesses, and never collides with any guest TLB mapping.
    pub fn initialize_invalid_tlb_entries(&mut self) {
        const K0BASE_SIGN_EXTENDED: u64 = 0xffff_ffff_8000_0000;
        self.tlb_entries.replace(std::array::from_fn(|index| TlbEntryRaw {
            page_mask: 0,
            entry_hi: K0BASE_SIGN_EXTENDED | ((index as u64) << 13),
            entry_lo0: 0,
            entry_lo1: 0,
        }));
    }

    /// Current COP0 Random value. VR4300 User's Manual section 5.3.1 defines
    /// the inclusive range from 31 through Wired and the Wired-write reset to
    /// 31. Wired=31 therefore denotes the stable one-entry range containing 31.
    #[inline]
    pub fn cop0_random(&self) -> u32 {
        31u32.wrapping_sub(self.reduced_cop0_random_phase()) & 63
    }

    fn reduced_cop0_random_phase(&self) -> u32 {
        (self.cop0_random_phase % u64::from(random_span(self.cop0_wired))) as u32
    }

    /// Advance Random by fn64's charged guest-instruction units.
    ///
    /// The arbitrary-PC generated and interpreter lanes call this at their
    /// explicit instruction boundaries. This is a bounded deterministic clock
    /// policy, not a claim about the silicon cycle at which Random changes:
    /// an ordinary successful instruction advances once, a branch/delay pair
    /// advances twice, including the runner's charged unit for an annulled
    /// likely slot, and a faulting straight instruction does not advance.
    /// Whole-function execution has no such boundary and deliberately does
    /// not call it; TLBWR remains loud in that lane.
    #[inline]
    pub fn advance_cop0_random(&mut self, instructions: u32) {
        self.cop0_random_phase += u64::from(instructions);
    }

    /// `tlbwr`: record the staged entry at the current Random index.
    ///
    /// Random is sampled before the TLBWR instruction itself advances the
    /// instruction clock, matching the ordinary read-before-retire ordering
    /// used by the arbitrary-PC lanes. Bit 5 of Random is ignored (VR4300
    /// User's Manual, 5.4.2).
    pub fn tlbwr_record(&mut self) {
        let index = self.cop0_random() & 31;
        self.tlb_entries
            .write(index as usize, self.staged_tlb_entry());
    }

    /// `tlbr`: load the staged COP0 registers from the indexed TLB entry.
    ///
    /// VR4300 User's Manual section 5.4.11 names exactly these four
    /// destinations. Index bit 5 and the probe-failure bit do not participate
    /// in the 32-entry array index.
    pub fn tlbr_read(&mut self) {
        let entry = self.tlb_entries[(self.cop0_index & 31) as usize];
        self.cop0_page_mask = entry.page_mask;
        self.cop0_entry_hi = entry.entry_hi;
        self.cop0_entry_lo0 = entry.entry_lo0;
        self.cop0_entry_lo1 = entry.entry_lo1;
    }

    /// `tlbp`: probe all recorded entries using VPN2/PageMask plus ASID or the
    /// entry's paired Global bits, and publish the result in COP0 Index.
    ///
    /// Valid and Dirty do not participate in a tag match. More than one match
    /// is architecturally undefined, so the deterministic runtime traps rather
    /// than selecting an arbitrary entry. On a miss the architecture leaves
    /// the low Index field unpredictable; fn64's bounded deterministic policy
    /// clears that field and sets only the probe-failure bit.
    pub fn tlbp_probe(&mut self) {
        const VPN2_MASK: u64 = 0xc000_00ff_ffff_e000;
        const PAGE_MASK: u64 = 0x01ff_e000;
        const ASID_MASK: u64 = 0x0000_00ff;
        const GLOBAL: u32 = 1;

        let probe = self.cop0_entry_hi;
        let mut matched = None;
        for (index, entry) in self.tlb_entries.iter().enumerate() {
            let compared_vpn = VPN2_MASK & !(u64::from(entry.page_mask) & PAGE_MASK);
            let vpn_matches = (probe ^ entry.entry_hi) & compared_vpn == 0;
            let global = entry.entry_lo0 & GLOBAL != 0 && entry.entry_lo1 & GLOBAL != 0;
            let asid_matches = (probe ^ entry.entry_hi) & ASID_MASK == 0;
            if vpn_matches && (global || asid_matches) && matched.replace(index).is_some() {
                trap_unsupported(
                    "TLBP found multiple matching entries; VR4300 behavior is undefined",
                );
            }
        }
        self.cop0_index = matched.map_or(1 << 31, |index| index as u32);
    }

    fn cpu_mode(&self) -> CpuMode {
        const STATUS_EXL: u32 = 1 << 1;
        const STATUS_ERL: u32 = 1 << 2;
        const STATUS_KSU_MASK: u32 = 0b11 << 3;

        if self.cop0_status & (STATUS_EXL | STATUS_ERL) != 0 {
            return CpuMode::Kernel;
        }
        match (self.cop0_status & STATUS_KSU_MASK) >> 3 {
            0 => CpuMode::Kernel,
            1 => CpuMode::Supervisor,
            // 3 is reserved: docs/HARDWARE-AMBIGUITY.md, 51.
            _ => CpuMode::User,
        }
    }

    /// Whether COP0 is usable for the current Status. EXL/ERL force kernel
    /// mode; ordinary KSU=Kernel is always authorized; User and Supervisor
    /// require CU0. This predicate is shared by emitted-bank and interpreter
    /// guards so privilege is checked before any COP0-specific effect.
    pub fn cop0_usable(&self) -> bool {
        const STATUS_CU0: u32 = 1 << 28;

        self.in_kernel_mode() || self.cop0_status & STATUS_CU0 != 0
    }

    /// Whether direct-mapped code may be fetched. User and Supervisor mode take
    /// an address error there instead.
    #[inline]
    pub fn in_kernel_mode(&self) -> bool {
        const STATUS_EXL: u32 = 1 << 1;
        const STATUS_ERL: u32 = 1 << 2;
        const STATUS_KSU_MASK: u32 = 0b11 << 3;

        self.cop0_status & (STATUS_EXL | STATUS_ERL) != 0
            || self.cop0_status & STATUS_KSU_MASK == 0
    }

    /// Whether Status.RE (bit 25) reverses endianness: active only in User
    /// mode (KSU >= 2 with EXL and ERL clear).
    #[inline]
    pub fn reverse_endian_active(&self) -> bool {
        const STATUS_RE: u32 = 1 << 25;

        self.cop0_status & STATUS_RE != 0 && self.cpu_mode() == CpuMode::User
    }

    /// Low-address XOR applied after translation under Reverse Endian: 7 for
    /// byte or partial word/dword accesses, 6 for halfwords, 4 for words and
    /// instruction fetches, and 0 when Reverse Endian is inactive.
    #[inline]
    pub fn re_xor(&self, mask: u64) -> u64 {
        if self.reverse_endian_active() {
            mask
        } else {
            0
        }
    }

    /// Classify one effective address before translation.
    ///
    /// VR4300 User's Manual chapter 3, Tables 3-2 through 3-4, define the
    /// UX/SX/KX-selected user, supervisor, and kernel spaces. Kernel XKPHYS
    /// requires VA[58:32]=0 and supplies PA[31:0] directly; mapped 64-bit
    /// spaces implement VA[39:0] plus EntryHi.Region.
    fn classify_data_address(&self, vaddr: u64) -> Result<AddressRoute, ()> {
        const STATUS_ERL: u32 = 1 << 2;
        const LOW_40_MAX: u64 = 0x0000_00ff_ffff_ffff;
        const SUPERVISOR_64_START: u64 = 0x4000_0000_0000_0000;
        const SUPERVISOR_64_END: u64 = 0x4000_00ff_ffff_ffff;
        const KERNEL_64_START: u64 = 0xc000_0000_0000_0000;
        const KERNEL_64_END: u64 = 0xc000_00ff_7fff_ffff;

        let mode = self.cpu_mode();
        let extended = self.has_64_bit_addresses(mode);
        if !extended {
            return self.classify_32_bit_address(mode, vaddr);
        }
        if mode == CpuMode::Kernel && self.cop0_status & STATUS_ERL != 0 && vaddr <= 0x7fff_ffff {
            return Ok(AddressRoute::DirectPhysical {
                physical: vaddr as u32,
                uncached: true,
            });
        }

        let mapped = AddressRoute::Mapped {
            address: vaddr,
            extended: true,
        };
        match mode {
            CpuMode::User => (vaddr <= LOW_40_MAX).then_some(mapped).ok_or(()),
            CpuMode::Supervisor => {
                if vaddr <= LOW_40_MAX
                    || (SUPERVISOR_64_START..=SUPERVISOR_64_END).contains(&vaddr)
                    || (0xffff_ffff_c000_0000..=0xffff_ffff_dfff_ffff).contains(&vaddr)
                {
                    Ok(mapped)
                } else {
                    Err(())
                }
            }
            CpuMode::Kernel => {
                if vaddr <= LOW_40_MAX {
                    if self.cop0_status & STATUS_ERL != 0 {
                        return Err(());
                    }
                    return Ok(mapped);
                }
                if (SUPERVISOR_64_START..=SUPERVISOR_64_END).contains(&vaddr) {
                    return Ok(mapped);
                }
                if vaddr >> 62 == 0b10 {
                    return if vaddr & 0x07ff_ffff_0000_0000 == 0 {
                        Ok(AddressRoute::DirectPhysical {
                            physical: vaddr as u32,
                            uncached: ((vaddr >> 59) as u32 & 0b111) == 2,
                        })
                    } else {
                        Err(())
                    };
                }
                if (KERNEL_64_START..=KERNEL_64_END).contains(&vaddr)
                    || (0xffff_ffff_c000_0000..=u64::MAX).contains(&vaddr)
                {
                    return Ok(mapped);
                }
                if (0xffff_ffff_8000_0000..=0xffff_ffff_bfff_ffff).contains(&vaddr) {
                    return Ok(AddressRoute::DirectVirtual(vaddr));
                }
                Err(())
            }
        }
    }

    /// [`Self::classify_data_address`] with 32-bit addresses. Below 0x8000_0000
    /// no upper bits make an address invalid, but outside User mode a TLB entry
    /// has to match them. From there on the address has to be sign-extended.
    /// `docs/HARDWARE-AMBIGUITY.md`, 51.
    fn classify_32_bit_address(&self, mode: CpuMode, vaddr: u64) -> Result<AddressRoute, ()> {
        const STATUS_ERL: u32 = 1 << 2;

        let low = vaddr as u32;
        let mapped = |address| {
            Ok(AddressRoute::Mapped {
                address,
                extended: false,
            })
        };
        if low < 0x8000_0000 {
            return match mode {
                CpuMode::User => mapped(low.into()),
                CpuMode::Kernel if self.cop0_status & STATUS_ERL != 0 => {
                    Ok(AddressRoute::DirectPhysical {
                        physical: low,
                        uncached: true,
                    })
                }
                CpuMode::Kernel | CpuMode::Supervisor => mapped(vaddr),
            };
        }
        if vaddr >> 32 != u64::from(u32::MAX) {
            return Err(());
        }
        match (mode, low >> 29) {
            (CpuMode::Kernel, 4 | 5) => Ok(AddressRoute::DirectVirtual(vaddr)),
            (CpuMode::Kernel, _) | (CpuMode::Supervisor, 6) => mapped(vaddr),
            (CpuMode::User | CpuMode::Supervisor, _) => Err(()),
        }
    }

    /// What an exception for `vaddr` writes to BadVAddr, and the address whose
    /// page it writes to Context, XContext and EntryHi. They differ only below
    /// 0x8000_0000 in 32-bit User mode: `docs/HARDWARE-AMBIGUITY.md`, 51.
    pub(crate) fn reported_fault_addresses(&self, vaddr: u64) -> (u64, u64) {
        let mode = self.cpu_mode();
        if mode != CpuMode::User || self.has_64_bit_addresses(mode) || vaddr & 0x8000_0000 != 0 {
            return (vaddr, vaddr);
        }
        (vaddr & 0x3fff_ff00_ffff_ffff, u64::from(vaddr as u32))
    }

    /// Translate one VR4300 guest data address.
    ///
    /// Chapter 3 supplies the segment classifier above plus PageMask,
    /// EntryLo0/1, Region/VPN2, ASID/global, V, D, and PFN rules. Address-space
    /// and privilege failures return AdEL/AdES currency before any TLB lookup
    /// or memory side effect. Instruction fetch retains a separate 32-bit-PC
    /// boundary in [`Self::translate_instruction_address`].
    /// Translate `vaddr` and report whether the architectural access bypasses
    /// the data cache (VR4300 User's Manual 5.2.4 / Table 5-3: KSEG1, KSEG0
    /// when `Config.K0 == 2`, ERL unmapped low 2 GiB, XKPHYS with `VA[61:59]
    /// == 2`, or a TLB page with `EntryLo.C == 2`).
    #[inline]
    pub(crate) fn translate_data_address_uncached(
        &self,
        vaddr: u64,
        access: DataAccessKind,
    ) -> Result<(TranslatedDataAddress, bool), DataAccessError> {
        const UNCACHED_COHERENCY: u32 = 2;
        if self.maps_kseg_directly(vaddr) {
            let uncached =
                vaddr & (1 << 29) != 0 || (self.cop0_config.raw() & 0b111) == UNCACHED_COHERENCY;
            return Ok((TranslatedDataAddress::Direct(vaddr), uncached));
        }
        trap_undefined_translation(self.translate_data_address_uncached_diagnostic(vaddr, access))
    }

    #[inline]
    fn translate_data_address_uncached_diagnostic(
        &self,
        vaddr: u64,
        access: DataAccessKind,
    ) -> Result<(TranslatedDataAddress, bool), InstructionTranslationDiagnosticErrorV1> {
        const UNCACHED_COHERENCY: u32 = 2;
        let route = self.classify_data_address(vaddr).map_err(|()| {
            InstructionTranslationDiagnosticErrorV1::Access(DataAccessError::AddressError {
                vaddr,
                access,
            })
        })?;
        match route {
            AddressRoute::DirectVirtual(address) => {
                let uncached = address & (1 << 29) != 0
                    || (self.cop0_config.raw() & 0b111) == UNCACHED_COHERENCY;
                Ok((TranslatedDataAddress::Direct(address), uncached))
            }
            AddressRoute::DirectPhysical { physical, uncached } => {
                Ok((TranslatedDataAddress::DirectPhysical(physical), uncached))
            }
            AddressRoute::Mapped { address, extended } => {
                self.translate_mapped_data_address_uncached_diagnostic(
                    vaddr, address, access, extended,
                )
            }
        }
    }

    fn translate_mapped_data_address_uncached_diagnostic(
        &self,
        vaddr: u64,
        address: u64,
        access: DataAccessKind,
        extended: bool,
    ) -> Result<(TranslatedDataAddress, bool), InstructionTranslationDiagnosticErrorV1> {
        const UNCACHED_COHERENCY: u32 = 2;
        self.scan_tlb(vaddr, address, access, extended)
            .map(|page| {
                (
                    TranslatedDataAddress::Mapped(page.physical),
                    page.coherency == UNCACHED_COHERENCY,
                )
            })
    }

    #[inline]
    pub fn translate_data_address(
        &self,
        vaddr: u64,
        access: DataAccessKind,
    ) -> Result<TranslatedDataAddress, DataAccessError> {
        if self.maps_kseg_directly(vaddr) {
            return Ok(TranslatedDataAddress::Direct(vaddr));
        }
        self.translate_classified_data_address(vaddr, access)
    }

    /// Kernel mode (32-bit or 64-bit `KX=1`, including `EXL`/`ERL`) through
    /// sign-extended KSEG0/KSEG1, where nearly every access goes. Both
    /// `classify_data_address` and `classify_32_bit_address` give the same
    /// `DirectVirtual` route with zero reverse-endian XOR.
    #[inline(always)]
    pub(crate) fn maps_kseg_directly(&self, vaddr: u64) -> bool {
        self.in_kernel_mode() && vaddr.wrapping_sub(RDRAM_VBASE) < 0x4000_0000
    }

    #[inline(never)]
    fn translate_classified_data_address(
        &self,
        vaddr: u64,
        access: DataAccessKind,
    ) -> Result<TranslatedDataAddress, DataAccessError> {
        trap_undefined_translation(self.translate_data_address_diagnostic(vaddr, access))
    }

    /// Classify `vaddr` and take the two direct routes inline; the mapped
    /// route (needing a TLB scan) is out of line in
    /// [`Self::translate_mapped_data_address_diagnostic`].
    ///
    /// Split from one function so the common case -- kseg0/kseg1 and
    /// XKPHYS/compatibility direct addresses, which is what every ordinary
    /// N64 title's load/store traffic resolves to -- stays small enough for
    /// LLVM to inline into its many `_translated` call sites. The undivided
    /// function's body (TLB linear scan, up to 32 entries, plus every TLB
    /// fault's error construction) was too large for automatic inlining to
    /// consider profitable regardless of `#[inline]` on the callers; a
    /// live `sample` on a windowed RT64 run found this address-
    /// translation cost the single largest per-instruction cost after
    /// `verify_precompiled_instruction_word` was disabled by the shard
    /// build script. Splitting does not change any observable result: every
    /// TranslatedDataAddress/error variant this used to return, it still
    /// returns, from whichever function now owns that branch.
    #[inline]
    fn translate_data_address_diagnostic(
        &self,
        vaddr: u64,
        access: DataAccessKind,
    ) -> Result<TranslatedDataAddress, InstructionTranslationDiagnosticErrorV1> {
        let route = self.classify_data_address(vaddr).map_err(|()| {
            InstructionTranslationDiagnosticErrorV1::Access(DataAccessError::AddressError {
                vaddr,
                access,
            })
        })?;
        match route {
            AddressRoute::DirectVirtual(address) => Ok(TranslatedDataAddress::Direct(address)),
            AddressRoute::DirectPhysical { physical, .. } => {
                Ok(TranslatedDataAddress::DirectPhysical(physical))
            }
            AddressRoute::Mapped { address, extended } => {
                self.translate_mapped_data_address_diagnostic(vaddr, address, access, extended)
            }
        }
    }

    /// The out-of-line TLB-scan path `translate_data_address_diagnostic`
    /// delegates `AddressRoute::Mapped` to. See that function's doc for why
    /// this is a separate, deliberately non-`#[inline]` function. An entry has
    /// to match `address`; a fault reports `vaddr`.
    fn translate_mapped_data_address_diagnostic(
        &self,
        vaddr: u64,
        address: u64,
        access: DataAccessKind,
        extended: bool,
    ) -> Result<TranslatedDataAddress, InstructionTranslationDiagnosticErrorV1> {
        self.scan_tlb(vaddr, address, access, extended)
            .map(|page| TranslatedDataAddress::Mapped(page.physical))
    }

    #[inline(always)]
    fn scan_tlb(
        &self,
        vaddr: u64,
        address: u64,
        access: DataAccessKind,
        extended: bool,
    ) -> Result<MappedAddress, InstructionTranslationDiagnosticErrorV1> {
        const PAGE_MASK_BITS: u32 = 0x01ff_e000;
        const VPN2_BITS: u64 = 0x0000_00ff_ffff_e000;
        const REGION_BITS: u64 = 0xc000_0000_0000_0000;
        const ASID_BITS: u64 = 0xff;
        const GLOBAL: u32 = 1;
        const VALID: u32 = 1 << 1;
        const DIRTY: u32 = 1 << 2;

        let low = vaddr as u32;

        let mut matched = None;
        for (index, entry) in self.tlb_entries.iter().copied().enumerate() {
            let page_mask = entry.page_mask & PAGE_MASK_BITS;
            if !matches!(
                page_mask,
                0 | 0x0000_6000
                    | 0x0001_e000
                    | 0x0007_e000
                    | 0x001f_e000
                    | 0x007f_e000
                    | 0x01ff_e000
            ) {
                return Err(
                    InstructionTranslationDiagnosticErrorV1::InvalidPageMaskEncoding {
                        index,
                        page_mask_raw: entry.page_mask,
                    },
                );
            }
            let compared_vpn = (VPN2_BITS & !(u64::from(page_mask))) | REGION_BITS;
            let vpn_matches = (address ^ entry.entry_hi) & compared_vpn == 0;
            let global = entry.entry_lo0 & GLOBAL != 0 && entry.entry_lo1 & GLOBAL != 0;
            let asid_matches = (self.cop0_entry_hi ^ entry.entry_hi) & ASID_BITS == 0;
            if vpn_matches && (global || asid_matches) {
                if let Some((first_index, _)) = matched {
                    return Err(
                        InstructionTranslationDiagnosticErrorV1::MultipleTlbMatches {
                            vaddr,
                            first_index,
                            second_index: index,
                        },
                    );
                }
                matched = Some((index, entry));
            }
        }

        let Some((_index, entry)) = matched else {
            return Err(InstructionTranslationDiagnosticErrorV1::Access(
                DataAccessError::Tlb(TlbFault {
                    vaddr,
                    access,
                    kind: TlbFaultKind::Refill,
                    extended,
                }),
            ));
        };
        let page_mask = entry.page_mask & PAGE_MASK_BITS;
        let page_size = (page_mask + 0x2000) >> 1;
        let entry_lo = if low & page_size == 0 {
            entry.entry_lo0
        } else {
            entry.entry_lo1
        };
        if entry_lo & VALID == 0 {
            return Err(InstructionTranslationDiagnosticErrorV1::Access(
                DataAccessError::Tlb(TlbFault {
                    vaddr,
                    access,
                    kind: TlbFaultKind::Invalid,
                    extended,
                }),
            ));
        }
        if access == DataAccessKind::Store && entry_lo & DIRTY == 0 {
            return Err(InstructionTranslationDiagnosticErrorV1::Access(
                DataAccessError::Tlb(TlbFault {
                    vaddr,
                    access,
                    kind: TlbFaultKind::Modified,
                    extended,
                }),
            ));
        }

        // User's Manual figure 3-10 defines the VR4300 EntryLo PFN as the 20
        // bits 25:6 and bits 31:26 as zero. The accompanying LLAddr text
        // confirms that PA(31) is this processor's most-significant physical
        // address bit (unlike the 36-bit VR4000). Keep the complete 32-bit
        // result here; the backing boundary below rejects rather than aliases
        // physical addresses outside the N64's 29-bit direct window.
        let physical_page = ((entry_lo & 0x03ff_ffc0) << 6) & !(page_size - 1);
        Ok(MappedAddress {
            physical: physical_page | (low & (page_size - 1)),
            coherency: entry_lo >> 3 & 0b111,
        })
    }

    /// The physical address of a load or store that goes through the data
    /// cache, or `None` for one that does not.
    ///
    /// UM 5.2.4 and Table 5-3: KSEG1 never does, XKPHYS says so in VA[61:59],
    /// KSEG0 in Config.K0 and a mapped page in EntryLo.C. Of the eight values
    /// only 2 means uncached on this processor. With Status.ERL the low 2 GiB
    /// are uncached.
    #[inline]
    pub(crate) fn cached_data_address(
        &self,
        vaddr: u64,
        access: DataAccessKind,
    ) -> Result<Option<u32>, DataAccessError> {
        if self.maps_kseg_directly(vaddr) {
            return self.cached_route(vaddr, AddressRoute::DirectVirtual(vaddr), access);
        }
        let route = self
            .classify_data_address(vaddr)
            .map_err(|()| DataAccessError::AddressError { vaddr, access })?;
        self.cached_route(vaddr, route, access)
    }

    /// [`Self::cached_data_address`] for a fetch from `vaddr`, which must
    /// translate.
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    pub(crate) fn cached_fetch_address(&self, vaddr: u64) -> Option<u32> {
        let access = DataAccessKind::Load;
        let cached = if self.is_wide_fetch_in_32_bit_mode(vaddr) {
            self.wide_fetch_route(vaddr)
                .and_then(|route| self.cached_route(vaddr, route, access))
        } else {
            self.cached_data_address(vaddr, access)
        };
        cached.expect("the fetch has been translated")
    }

    #[inline]
    fn cached_route(
        &self,
        vaddr: u64,
        route: AddressRoute,
        access: DataAccessKind,
    ) -> Result<Option<u32>, DataAccessError> {
        const UNCACHED: u32 = 2;
        let (physical, coherency) = match route {
            AddressRoute::DirectVirtual(address) if address & (1 << 29) != 0 => return Ok(None),
            AddressRoute::DirectVirtual(address) => {
                (address as u32 & 0x1fff_ffff, self.cop0_config.raw() & 0b111)
            }
            AddressRoute::DirectPhysical { uncached: true, .. } => return Ok(None),
            AddressRoute::DirectPhysical {
                physical,
                uncached: false,
            } => return Ok(Some(physical)),
            AddressRoute::Mapped { address, extended } => {
                let page = trap_undefined_translation(self.scan_tlb(vaddr, address, access, extended))?;
                (page.physical, page.coherency)
            }
        };
        Ok((coherency != UNCACHED).then_some(physical))
    }

    /// Translate one architectural instruction address to physical
    /// instruction-word identity.
    ///
    /// VR4300 User's Manual chapter 3 supplies the same KSEG0/KSEG1 direct and
    /// KUSEG/KSSEG/KSEG3 TLB geometry used by data translation. Fetch differs
    /// at the result boundary: callers receive only the physical address and
    /// must retain the architectural VA separately for branch/link/EPC state.
    pub fn translate_instruction_address(
        &self,
        vaddr: u64,
    ) -> Result<TranslatedInstructionAddress, DataAccessError> {
        if self.is_wide_fetch_in_32_bit_mode(vaddr) {
            return self.translate_wide_fetch_in_32_bit_mode(vaddr);
        }
        self.translate_fetch(vaddr, || {
            self.translate_data_address(vaddr, DataAccessKind::Load)
        })
    }

    #[inline]
    fn is_wide_fetch_in_32_bit_mode(&self, vaddr: u64) -> bool {
        WidePc::new(vaddr).is_some() && !self.has_64_bit_addresses(self.cpu_mode())
    }

    /// Unlike a load, a fetch from 0x8000_0000 up ignores that `vaddr` is not
    /// sign-extended: its low word picks the segment. In a mapped one a TLB
    /// entry has to match all of it (`docs/HARDWARE-AMBIGUITY.md`, entry 42).
    fn wide_fetch_route(&self, vaddr: u64) -> Result<AddressRoute, DataAccessError> {
        let in_upper_half = vaddr & 0x8000_0000 != 0;
        let segment = if in_upper_half {
            crate::GuestPc::new(vaddr as u32).sign_extended()
        } else {
            vaddr
        };
        match self.classify_data_address(segment) {
            Err(()) => Err(DataAccessError::AddressError { vaddr, access: DataAccessKind::Load }),
            Ok(AddressRoute::Mapped { extended, .. }) if in_upper_half => {
                Ok(AddressRoute::Mapped { address: vaddr, extended })
            }
            Ok(route) => Ok(route),
        }
    }

    #[cold]
    fn translate_wide_fetch_in_32_bit_mode(
        &self,
        vaddr: u64,
    ) -> Result<TranslatedInstructionAddress, DataAccessError> {
        let physical = match self.wide_fetch_route(vaddr)? {
            AddressRoute::DirectVirtual(address) => address as u32 & 0x1fff_ffff,
            AddressRoute::DirectPhysical { physical, .. } => physical,
            AddressRoute::Mapped { address, extended } => {
                let scan = self.scan_tlb(vaddr, address, DataAccessKind::Load, extended);
                trap_undefined_translation(scan)?.physical
            }
        };
        Ok(TranslatedInstructionAddress::new(physical))
    }

    /// Whether `mode` uses 64-bit addresses (Status.KX, SX or UX).
    fn has_64_bit_addresses(&self, mode: CpuMode) -> bool {
        const STATUS_UX: u32 = 1 << 5;
        const STATUS_SX: u32 = 1 << 6;
        const STATUS_KX: u32 = 1 << 7;
        let bit = match mode {
            CpuMode::Kernel => STATUS_KX,
            CpuMode::Supervisor => STATUS_SX,
            CpuMode::User => STATUS_UX,
        };
        self.cop0_status & bit != 0
    }

    /// The full address of the instruction that `low` names, once. An exception
    /// or a transfer consumes [`Self::wide_pc`].
    pub(crate) fn take_full_pc(&mut self, low: crate::GuestPc) -> u64 {
        match self.wide_pc.take() {
            Some(wide) => {
                assert_eq!(wide.low(), low, "the wide PC is not at this instruction");
                wide.get()
            }
            None => low.sign_extended(),
        }
    }

    /// The physical address `scan` gives for a fetch from `vaddr`. Skips the
    /// scan of the TLB if an earlier one translated the page.
    ///
    /// Only a success is remembered, so every fault and trap comes from `scan`.
    #[inline]
    fn translate_fetch<E>(
        &self,
        vaddr: u64,
        scan: impl Fn() -> Result<TranslatedDataAddress, E>,
    ) -> Result<TranslatedInstructionAddress, E> {
        let address = FetchAddress::new(vaddr, self.cop0_status, self.cop0_entry_hi);
        if let Some(physical) = address.and_then(|to| self.tlb_entries.remembered_fetch(to)) {
            debug_assert!(
                matches!(scan(), Ok(TranslatedDataAddress::Mapped(live)) if live == physical),
                "fetch from {vaddr:#x} no longer translates to {physical:#x}"
            );
            return Ok(TranslatedInstructionAddress::new(physical));
        }
        let physical = match scan()? {
            TranslatedDataAddress::Direct(_) => vaddr as u32 & 0x1fff_ffff,
            TranslatedDataAddress::DirectPhysical(physical) => physical,
            TranslatedDataAddress::Mapped(physical) => {
                if let Some(address) = address {
                    self.tlb_entries.remember_fetch(address, physical);
                }
                physical
            }
        };
        Ok(TranslatedInstructionAddress::new(physical))
    }

    /// Translate one 32-bit instruction address for diagnostic tooling.
    /// Unlike [`Self::translate_instruction_address`], architecturally
    /// undefined TLB inputs are returned as typed blockers rather than loud
    /// execution traps.
    pub fn translate_instruction_address_diagnostic_v1(
        &self,
        vaddr: u32,
    ) -> Result<TranslatedInstructionAddress, InstructionTranslationDiagnosticErrorV1> {
        let vaddr64 = crate::GuestPc::new(vaddr).sign_extended();
        self.translate_fetch(vaddr64, || {
            self.translate_data_address_diagnostic(vaddr64, DataAccessKind::Load)
        })
    }

    /// Physical address of a load from the full 64-bit `vaddr`, for diagnostic
    /// tooling. `None` when it does not translate; never traps.
    pub fn translate_load_address_diagnostic_v1(&self, vaddr: u64) -> Option<u32> {
        match self
            .translate_data_address_diagnostic(vaddr, DataAccessKind::Load)
            .ok()?
        {
            TranslatedDataAddress::Direct(address) => Some(address as u32 & 0x1fff_ffff),
            TranslatedDataAddress::DirectPhysical(physical)
            | TranslatedDataAddress::Mapped(physical) => Some(physical),
        }
    }

    /// PClocks since the Count base, including its half-rate phase.
    #[inline]
    fn count_cycles(&self, slice_cycles: u64) -> u64 {
        let base = self.cop0_count_write_anchor.map_or(0, |a| u64::from(a.slice_cycles));
        slice_cycles.saturating_sub(base) + u64::from(self.cop0_count_phase)
    }

    #[inline]
    fn block_cycles(retired: u32) -> u64 {
        u64::from(host::mmio_turn_base()) + u64::from(retired) + u64::from(host::mmio_stall_cycles())
    }

    /// Sample Count at half the CPU rate without advancing the executor.
    /// Issue includes the current interlock and the branch preceding a slot.
    #[inline]
    pub fn read_cop0_count_interior(&self, retired_since_entry: u32) -> u32 {
        let cycles = if crate::cpi::issue_timing() {
            host::mmio_elapsed_cycles() + u64::from(self.cop0_count_phase)
        } else {
            self.count_cycles(Self::block_cycles(retired_since_entry))
        };
        self.cop0_count.wrapping_add((cycles / 2) as u32)
    }

    /// Project only IP7. Issue already samples interrupt lines at the word
    /// boundary. The executor owns delivery and the persistent timer latch.
    pub fn read_cop0_cause_interior(&self, retired_since_entry: u32) -> u32 {
        let cause = self.read_cop0(13);
        let ip7 = crate::execution::CpuInterruptLine::TIMER.cause_bit();
        if cause & ip7 != 0 || crate::cpi::issue_timing() {
            return cause;
        }
        let now = self.count_cycles(Self::block_cycles(retired_since_entry)) / 2;
        let acknowledged = self.cop0_compare_write.map_or(0, |pending| {
            self.count_cycles(u64::from(pending.resolve().cycles)) / 2
        });
        // VR4300 UM 6.3.3-4: match on an increment onto Compare. Equality
        // at the write itself waits for a full wrap (ambiguity 31).
        let start = self.cop0_count.wrapping_add(acknowledged as u32);
        let distance = match self.cop0_compare.wrapping_sub(start) {
            0 => 1u64 << 32,
            ticks => u64::from(ticks),
        };
        if now >= acknowledged + distance { cause | ip7 } else { cause }
    }

    /// Signed word multiplication (`MULT`). The multiplier takes all of `rs` and
    /// the low 35 bits of `rt`, which shows only if one of them is not a
    /// sign-extended word: `docs/HARDWARE-AMBIGUITY.md`, 50.
    #[inline]
    pub fn mult_s32(&mut self, rs: u64, rt: u64) {
        let product = (rs as i64).wrapping_mul((rt as i64) << 29 >> 29);
        self.lo = product as i32 as u64;
        self.hi = (product >> 32) as i32 as u64;
    }

    /// Signed word division (`DIV`). The zero-divisor results and the VR4300
    /// r2.2 non-sign-extended divisor recurrence are recorded in
    /// `docs/HARDWARE-AMBIGUITY.md` ("Integer division by zero" and entry 72).
    #[inline]
    pub fn div_s32(&mut self, rs: u64, rt: u64) {
        let dividend = rs as i32;
        let divisor = rt as i32;
        if rt == divisor as i64 as u64 {
            if divisor == 0 {
                self.lo = if dividend < 0 { 1 } else { u64::MAX };
                self.hi = dividend as i64 as u64;
            } else {
                self.lo = dividend.wrapping_div(divisor) as i64 as u64;
                self.hi = dividend.wrapping_rem(divisor) as i64 as u64;
            }
            return;
        }
        self.div_s32_non_sign_extended(dividend, rt);
    }

    #[cold]
    #[inline(never)]
    fn div_s32_non_sign_extended(&mut self, dividend: i32, rt: u64) {
        const MASK_67: u128 = (1u128 << 67) - 1;
        let rs_neg = dividend < 0;
        let rt_neg = (rt as i32) < 0;
        let mut q_shift = dividend.unsigned_abs();
        let d64 = if rt_neg { rt.wrapping_neg() } else { rt } as i64;
        let d = (d64 as i128 as u128) & MASK_67;
        let inv_d = (!d) & MASK_67;

        let mut rem: u128 = 0;
        let mut quotient: u32 = 0;
        let mut carry: u128 = 1;
        for _ in 0..32 {
            let bit = u128::from(q_shift >> 31);
            q_shift <<= 1;
            rem = ((rem << 1) | bit) & MASK_67;
            let sum = if carry != 0 {
                rem + inv_d + 1
            } else {
                rem + d
            };
            carry = (sum >> 67) & 1;
            rem = sum & MASK_67;
            quotient = (quotient << 1) | (carry as u32);
        }
        if carry == 0 {
            rem = (rem + d) & MASK_67;
        }
        if rs_neg != rt_neg {
            quotient = quotient.wrapping_neg();
        }
        let rem32 = if rs_neg {
            (rem as u32).wrapping_neg()
        } else {
            rem as u32
        };
        self.lo = quotient as i32 as i64 as u64;
        self.hi = rem32 as i32 as i64 as u64;
    }

    /// VR4300 unsigned word division. Word HI/LO results are sign-extended,
    /// including the all-ones quotient on divide by zero.
    pub fn div_u32(&mut self, dividend: u32, divisor: u32) {
        if let Some(quotient) = dividend.checked_div(divisor) {
            self.lo = quotient as i32 as i64 as u64;
            self.hi = (dividend % divisor) as i32 as i64 as u64;
        } else {
            self.lo = u64::MAX;
            self.hi = (dividend as i32) as i64 as u64;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CountWriteAnchor {
    slice_cycles: u32,
    cpu_stalls_at_write: u32,
    /// When set by a native block-clock turn, the exact static + fetch CPU
    /// stalls up to and including the MTC0 Count so post-write stalls booked
    /// at turn exit are excluded.
    pre_write_cpu_stalls: Option<u32>,
    settled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingCompareWrite {
    write: CompareWrite,
    turn_base: u32,
    /// True if Compare was written after Count within the same unsettled turn
    /// (possible in a resident native block-clock turn), so settling Count's
    /// pre-write CPU stalls keeps Compare at the same post-Count delta.
    after_unsettled_count: bool,
}

impl PendingCompareWrite {
    const fn at_boundary(value: u32) -> Self {
        Self {
            write: CompareWrite { value, cycles: 0 },
            turn_base: 0,
            after_unsettled_count: false,
        }
    }

    const fn resolve(self) -> CompareWrite {
        CompareWrite {
            value: self.write.value,
            cycles: self.write.cycles.wrapping_add(self.turn_base),
        }
    }
}

mod cop0;
mod fpu_ops;
mod host;
mod tlb;
mod write_watch;
pub use cop0::{CompareWrite, Cop0ReadSource};
pub use fpu_ops::{round_ties_even_f32, round_ties_even_f64};
pub use host::*;
use crate::execution::WidePc;
use tlb::FetchAddress;
pub use tlb::{TLB_ENTRIES, Tlb};
pub use write_watch::{
    set_pre_store_watch, set_write_watch, StoreSite, WatchedWrite, WriteWatchHooks,
    EXCEPTION_VECTOR_REGION_BYTES,
};

#[cfg(test)]
mod tests;
