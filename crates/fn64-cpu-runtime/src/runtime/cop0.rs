//! What a move to or from each COP0 register does.
//!
//! The bit fields are the VR4300 User's Manual's (sections 5.4 and 6.3). It
//! leaves open what DMFC0 and DMTC0 do to a 32-bit register and what an
//! unassigned register holds. `docs/HARDWARE-AMBIGUITY.md`, entry 27, says what
//! fn64 does there and why.

use super::{trap_unsupported, RecompContext, Vr4300ConfigReg, VR4300_PRID};
use crate::execution::CpuInterruptLine;

const INDEX_WRITABLE: u32 = 1 << 31 | 0x3f;
const ENTRY_LO_WRITABLE: u32 = 0x3fff_ffff;
const CONTEXT_PTE_BASE: u64 = !0x007f_ffff;
const PAGE_MASK_WRITABLE: u32 = 0x01ff_e000;
const ENTRY_HI_WRITABLE: u64 = 0xc000_00ff_ffff_e0ff;
/// Bits 19 and 23 are always zero. Only a TLB shutdown sets bit 21.
const STATUS_WRITABLE: u32 = !(1 << 19 | 1 << 21 | 1 << 23);
const CAUSE_WRITABLE: u32 = 0b11 << 8;
const WATCH_LO_WRITABLE: u32 = !(1 << 2);
const WATCH_HI_WRITABLE: u32 = 0xf;
const XCONTEXT_PTE_BASE: u64 = !0x0000_0001_ffff_ffff;
const PERR_WRITABLE: u32 = 0xff;

const COMPARE: u8 = 11;

/// A Compare write that the live CPU clock has not seen yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompareWrite {
    pub value: u32,
    /// CPU cycles of the open slice in front of the write, as an interior Count
    /// read there has them: without those of the slice's earlier turns. Every
    /// deadline ahead of the Count the guest sees so stays ahead of the write.
    /// Zero from code that has no instruction clock. The issue clock ends the
    /// slice at the write and does not need it.
    pub cycles: u32,
}

/// Where the value of a COP0 register read comes from. The interpreter, the
/// emitter and the trap classifier share it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cop0ReadSource {
    /// The register file, through [`RecompContext::read_cop0_64`].
    Register,
    /// Count, which also moves with the instructions this block has retired.
    Count,
    /// Random, which needs an instruction clock.
    Random,
}

impl Cop0ReadSource {
    #[inline]
    pub const fn of(register: u8) -> Self {
        match register {
            1 => Self::Random,
            9 => Self::Count,
            _ => Self::Register,
        }
    }
}

impl RecompContext {
    /// The low word of COP0 register `reg`, which MFC0 sign-extends.
    #[inline]
    pub fn read_cop0(&self, reg: u8) -> u32 {
        self.read_cop0_64(reg) as u32
    }

    /// COP0 register `reg` as DMFC0 reads it. The upper half of a 32-bit
    /// register is zero.
    #[inline]
    pub fn read_cop0_64(&self, reg: u8) -> u64 {
        match reg {
            0 => self.cop0_index.into(),
            1 => self.cop0_random().into(),
            2 => self.cop0_entry_lo0.into(),
            3 => self.cop0_entry_lo1.into(),
            4 => self.cop0_context,
            5 => self.cop0_page_mask.into(),
            6 => self.cop0_wired.into(),
            8 => self.cop0_badvaddr,
            9 => self.cop0_count.into(),
            10 => self.cop0_entry_hi,
            11 => self.cop0_compare.into(),
            12 => self.cop0_status.into(),
            13 => self.cop0_cause.into(),
            14 => self.cop0_epc,
            15 => VR4300_PRID.into(),
            16 => self.cop0_config.raw().into(),
            17 => self.cop0_ll_addr.into(),
            18 => self.cop0_watch_lo.into(),
            19 => self.cop0_watch_hi.into(),
            20 => self.cop0_xcontext,
            26 => self.cop0_perr.into(),
            27 => 0, // CacheErr: the VR4300 has no cache parity.
            28 => self.cop0_tag_lo.into(),
            29 => 0, // TagHi
            30 => self.cop0_error_epc,
            7 | 21..=25 | 31 => self.cop0_write_latch,
            _ => unreachable!("a COP0 register field is five bits"),
        }
    }

    /// Write the sign-extended word `value` to COP0 register `reg`.
    #[inline]
    pub fn write_cop0(&mut self, reg: u8, value: u32) {
        self.write_cop0_64(reg, value as i32 as i64 as u64);
    }

    /// [`Self::write_cop0_64`] by the instruction behind `retired_since_entry`
    /// others of its turn. Compare matches only from there on.
    #[inline]
    pub fn write_cop0_64_interior(&mut self, reg: u8, value: u64, retired_since_entry: u32) {
        self.write_cop0_64(reg, value);
        if reg == COMPARE {
            // The cycles that a Count read by this instruction would add.
            let cycles = retired_since_entry.wrapping_add(super::host::mmio_stall_cycles());
            self.cop0_compare_write = Some(CompareWrite {
                value: value as u32,
                cycles,
            });
        }
    }

    /// Write COP0 register `reg`. MTC0 and DMTC0 both move the whole GPR.
    ///
    /// A Status write takes effect at the next block boundary. The device and
    /// clock layers own the hardware-pending lines in Cause.
    #[inline]
    pub fn write_cop0_64(&mut self, reg: u8, value: u64) {
        let word = value as u32;
        self.cop0_write_latch = value;
        match reg {
            0 => self.cop0_index = word & INDEX_WRITABLE,
            2 => self.cop0_entry_lo0 = word & ENTRY_LO_WRITABLE,
            3 => self.cop0_entry_lo1 = word & ENTRY_LO_WRITABLE,
            4 => {
                self.cop0_context =
                    value & CONTEXT_PTE_BASE | self.cop0_context & !CONTEXT_PTE_BASE;
            }
            5 => self.cop0_page_mask = word & PAGE_MASK_WRITABLE,
            6 => {
                if word > 31 {
                    trap_unsupported(format!(
                        "COP0 Wired value {word} exceeds the 32-entry VR4300 TLB"
                    ));
                }
                self.cop0_wired = word;
                self.cop0_random_phase = 0;
            }
            9 => {
                self.cop0_count = word;
                self.cop0_count_write = Some(word);
                if crate::cpi::issue_timing() {
                    super::request_interrupt_window_boundary();
                }
            }
            10 => self.cop0_entry_hi = value & ENTRY_HI_WRITABLE,
            COMPARE => {
                self.cop0_compare = word;
                self.cop0_compare_write = Some(CompareWrite {
                    value: word,
                    cycles: 0,
                });
                if crate::cpi::issue_timing() {
                    super::request_interrupt_window_boundary();
                }
                self.cop0_cause &= !CpuInterruptLine::TIMER.cause_bit();
            }
            12 => {
                if word & (1 << 1) == 0 {
                    self.provenance.abandon_interrupt();
                }
                self.cop0_status = word & STATUS_WRITABLE | self.cop0_status & !STATUS_WRITABLE;
                self.note_interrupt_window();
            }
            13 => {
                self.cop0_cause = word & CAUSE_WRITABLE | self.cop0_cause & !CAUSE_WRITABLE;
                self.note_interrupt_window();
            }
            14 => self.cop0_epc = value,
            16 => self.cop0_config = Vr4300ConfigReg::from_mtc0(word),
            17 => self.cop0_ll_addr = word,
            18 => self.cop0_watch_lo = word & WATCH_LO_WRITABLE,
            19 => self.cop0_watch_hi = word & WATCH_HI_WRITABLE,
            20 => {
                self.cop0_xcontext =
                    value & XCONTEXT_PTE_BASE | self.cop0_xcontext & !XCONTEXT_PTE_BASE;
            }
            26 => self.cop0_perr = word & PERR_WRITABLE,
            28 => self.cop0_tag_lo = word,
            30 => self.cop0_error_epc = value,
            // Read-only: Random, BadVAddr, PRId, CacheErr and TagHi.
            1 | 8 | 15 | 27 | 29 => {}
            // Unassigned: only the latch holds the value.
            7 | 21..=25 | 31 => {}
            _ => unreachable!("a COP0 register field is five bits"),
        }
    }

    /// Whether DMFC0 and DMTC0 raise Reserved Instruction, as they do in 32-bit
    /// User and Supervisor mode. Coprocessor Unusable comes first.
    pub fn doubleword_cop0_move_reserved(&self) -> bool {
        const STATUS_KSU_SHIFT: u32 = 3;
        const STATUS_UX: u32 = 1 << 5;
        const STATUS_SX: u32 = 1 << 6;
        const SUPERVISOR: u32 = 1;

        !self.in_kernel_mode()
            && self.cop0_status
                & if self.cop0_status >> STATUS_KSU_SHIFT & 0b11 == SUPERVISOR {
                    STATUS_SX
                } else {
                    STATUS_UX
                }
                == 0
    }
}
