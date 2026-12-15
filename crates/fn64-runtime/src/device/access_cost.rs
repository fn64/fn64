//! How long one uncached VR4300 word access to a memory-mapped device stalls
//! the CPU, per physical region, in 93.75 MHz CPU cycles.
//!
//! Every CPU lane charges MMIO time from this one table: the generated-C lane
//! per access, the Rust block and dynamic lanes at their next checkpoint.
//! Byte and halfword accesses are one word transaction and cost the same.
//! Uncached RDRAM is not a device access and is not charged here.
//!
//! Each row cites its source. Only two regions have a documented read time;
//! the rest are marked as floors or derived. No allowed source documents a
//! write stall, so every write is free (ares' ISC model also charges 0 and
//! marks it unimplemented).

use super::{PiDomain, PiDomainTiming, RcpPiTiming};

/// Whether the CPU loads from or stores to the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmioAccess {
    Read,
    Write,
}

/// How a region's read time is determined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadCost {
    /// A fixed number of CPU cycles.
    Fixed(u32),
    /// One 32-bit PI bus read, timed by the domain's LAT/PWD/RLS registers.
    PiBus(PiDomain),
}

/// One contiguous physical device region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BusCostRow {
    pub start: u32,
    pub end: u32,
    pub name: &'static str,
    pub read: ReadCost,
    pub source: &'static str,
}

/// n64brew `Memory map`, "Range 0x0400'0000 - 0x04FF'FFFF (RCP registers)":
/// "the standard registers take only 5-6 PClock cycles". The upper bound,
/// because the figure leaves out the SysAD handshake.
pub const RCP_REGISTER_READ_CYCLES: u32 = 6;

/// Same section: "MI regs are a bit faster and take about 2 cycles".
pub const MI_REGISTER_READ_CYCLES: u32 = 2;

const N64BREW_RCP: &str =
    "n64brew Memory map, RCP registers: standard registers take 5-6 PClock cycles";
const FLOOR: &str = "no documented figure; charged the n64brew RCP register floor";
const PI_BUS: &str = "PI domain LAT/PWD/RLS bus timing (RcpPiTiming, n64brew PI_BSD_DOMn)";

/// Physical regions in address order. Addresses outside every row are not
/// device accesses (RDRAM) and cost nothing here.
pub const BUS_COST_TABLE: &[BusCostRow] = &[
    BusCostRow {
        start: 0x03F0_0000,
        end: 0x0400_0000,
        name: "RDRAM registers",
        read: ReadCost::Fixed(RCP_REGISTER_READ_CYCLES),
        source: FLOOR,
    },
    BusCostRow {
        start: 0x0400_0000,
        end: 0x0430_0000,
        name: "SP memory, SP and DP registers",
        read: ReadCost::Fixed(RCP_REGISTER_READ_CYCLES),
        source: N64BREW_RCP,
    },
    BusCostRow {
        start: 0x0430_0000,
        end: 0x0440_0000,
        name: "MI registers",
        read: ReadCost::Fixed(MI_REGISTER_READ_CYCLES),
        source: "n64brew Memory map, RCP registers: MI regs take about 2 cycles",
    },
    BusCostRow {
        start: 0x0440_0000,
        end: 0x0500_0000,
        name: "VI, AI, PI, RI and SI registers",
        read: ReadCost::Fixed(RCP_REGISTER_READ_CYCLES),
        source: N64BREW_RCP,
    },
    BusCostRow {
        start: 0x0500_0000,
        end: 0x0600_0000,
        name: "PI domain 2, address 1",
        read: ReadCost::PiBus(PiDomain::Domain2),
        source: PI_BUS,
    },
    BusCostRow {
        start: 0x0600_0000,
        end: 0x0800_0000,
        name: "PI domain 1, address 1",
        read: ReadCost::PiBus(PiDomain::Domain1),
        source: PI_BUS,
    },
    BusCostRow {
        start: 0x0800_0000,
        end: 0x1000_0000,
        name: "PI domain 2, address 2",
        read: ReadCost::PiBus(PiDomain::Domain2),
        source: PI_BUS,
    },
    BusCostRow {
        start: 0x1000_0000,
        end: 0x1FC0_0000,
        name: "PI domain 1, address 2 (cartridge ROM)",
        read: ReadCost::PiBus(PiDomain::Domain1),
        source: PI_BUS,
    },
    BusCostRow {
        start: 0x1FC0_0000,
        end: 0x1FD0_0000,
        name: "PIF ROM and RAM (SI external bus)",
        read: ReadCost::Fixed(RCP_REGISTER_READ_CYCLES),
        source: FLOOR,
    },
    BusCostRow {
        start: 0x1FD0_0000,
        end: 0x8000_0000,
        name: "PI domain 1, address 3",
        read: ReadCost::PiBus(PiDomain::Domain1),
        source: PI_BUS,
    },
];

/// The table row containing `physical`, if it is a device address.
pub fn bus_cost_row(physical: u32) -> Option<&'static BusCostRow> {
    BUS_COST_TABLE
        .iter()
        .find(|row| (row.start..row.end).contains(&physical))
}

/// CPU cycles one word access to `physical` stalls the VR4300. `pi_timing`
/// supplies the live domain registers for PI bus reads.
pub fn mmio_access_cycles(
    physical: u32,
    access: MmioAccess,
    pi_timing: impl FnOnce(PiDomain) -> PiDomainTiming,
) -> u32 {
    let Some(row) = bus_cost_row(physical) else {
        return 0;
    };
    match (access, row.read) {
        (MmioAccess::Write, _) => 0,
        (MmioAccess::Read, ReadCost::Fixed(cycles)) => cycles,
        (MmioAccess::Read, ReadCost::PiBus(domain)) => {
            u32::try_from(RcpPiTiming::direct_word_read_cycles(pi_timing(domain)))
                .expect("PI direct read cycles fit u32")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Retail cartridge header values (n64brew PI_BSD_DOMn: LAT 64, PWD 18,
    /// PGS 7, RLS 3).
    const RETAIL: PiDomainTiming = PiDomainTiming {
        latency: 0x40,
        pulse_width: 0x12,
        page_size: 0x07,
        release: 0x03,
    };

    fn read(physical: u32) -> u32 {
        mmio_access_cycles(physical, MmioAccess::Read, |_| RETAIL)
    }

    #[test]
    fn rows_are_ordered_and_disjoint() {
        for pair in BUS_COST_TABLE.windows(2) {
            assert!(pair[0].start < pair[0].end);
            assert!(pair[0].end <= pair[1].start, "{} overlaps {}", pair[0].name, pair[1].name);
        }
    }

    #[test]
    fn rcp_registers_cost_the_n64brew_figure() {
        for physical in [
            0x0400_0000, // DMEM
            0x0404_0010, // SP_STATUS
            0x0410_000C, // DP_STATUS
            0x0440_0010, // VI_V_CURRENT
            0x0450_000C, // AI_STATUS
            0x0460_0010, // PI_STATUS
            0x0470_0000, // RI_MODE
            0x0480_0018, // SI_STATUS
        ] {
            assert_eq!(read(physical), 6, "{physical:#010x}");
        }
        assert_eq!(read(0x0430_0008), 2, "MI_INTR");
    }

    #[test]
    fn floors_cover_rdram_registers_and_the_pif() {
        assert_eq!(read(0x03F0_0000), 6);
        assert_eq!(read(0x1FC0_07FC), 6);
    }

    #[test]
    fn a_cartridge_read_follows_the_domain_registers() {
        let retail = read(0x1000_0000);
        assert_eq!(retail, 194);
        assert!((130..=200).contains(&retail), "n64-systemtest: about 130-200");
        let slow = PiDomainTiming { latency: 0xff, ..RETAIL };
        assert!(mmio_access_cycles(0x1000_0000, MmioAccess::Read, |_| slow) > retail);
        let mut asked = None;
        mmio_access_cycles(0x0800_0000, MmioAccess::Read, |domain| {
            asked = Some(domain);
            RETAIL
        });
        assert_eq!(asked, Some(PiDomain::Domain2), "SRAM is domain 2");
    }

    #[test]
    fn writes_and_rdram_are_free() {
        assert_eq!(mmio_access_cycles(0x0404_0010, MmioAccess::Write, |_| RETAIL), 0);
        assert_eq!(mmio_access_cycles(0x1000_0000, MmioAccess::Write, |_| RETAIL), 0);
        assert_eq!(read(0x0000_1000), 0);
    }
}
