//! Derived cold-entry Count. See docs/DESIGN.md, "IPL3 elapsed Count".
use fn64_cpu_runtime::cpi::UNCACHED_FETCH_EXTRA_CYCLES;
use fn64_runtime::{
    device::access_cost::RCP_REGISTER_READ_CYCLES, DmaDirection, Ipl3Build, PiDeviceAddress,
    PiDmaRequest, PiDomainTiming, PiTimingModel, RcpPiTiming, RdramAddr,
};

const PAYLOAD: u32 = 1 << 20;
const WORDS: u64 = PAYLOAD as u64 / 4;
const UNCACHED: u64 = UNCACHED_FETCH_EXTRA_CYCLES as u64;
const IO: u64 = RCP_REGISTER_READ_CYCLES as u64;

struct BootWork {
    sp_fetches: u64,
    register_reads: u64,
    static_stalls: u64,
    setup_instructions: u64,
    poll_instructions: u64,
    checksum_instructions: u64,
}

impl BootWork {
    fn measured(build: Ipl3Build) -> Option<Self> {
        use Ipl3Build::*;
        let (
            sp_fetches,
            register_reads,
            static_stalls,
            setup_instructions,
            poll_instructions,
            checksum_instructions,
        ) = match build {
            Cic6101 => (437_102, 5_136, 15_386, 42, 37, 5_902_803),
            Cic6102Or7101 => (437_174, 5_132, 15_382, 42, 33, 5_902_803),
            Cic6103Or7103 | Alternate6103 => (440_356, 5_130, 15_380, 46, 17, 5_903_925),
            Cic6105Or7105 => (437_373, 5_164, 15_414, 46, 21, 7_213_741),
            Cic6106Or7106 => (441_266, 5_134, 15_914, 47, 17, 5_903_474),
            FlatHeader | Alternate6102 | PiStub | PiStubAlt | Cic7102 | Unrecognized => {
                return None
            }
        };
        Some(Self {
            sp_fetches,
            register_reads,
            static_stalls,
            setup_instructions,
            poll_instructions,
            checksum_instructions,
        })
    }

    fn elapsed(&self, build: Ipl3Build, header: [u8; 4]) -> u64 {
        let timing = PiDomainTiming {
            latency: header[3],
            pulse_width: header[2],
            page_size: header[1] & 15,
            release: (header[1] >> 4) & 3,
        };
        // The first Count write clears the entire prefix, including PIF time.
        let sp = self.sp_fetches * (1 + UNCACHED)
            + self.register_reads * IO
            + self.static_stalls
            + 5_232 * UNCACHED;
        let setup =
            self.setup_instructions + 2 * RcpPiTiming::direct_word_read_cycles(timing) + IO + 6;
        let request = PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0), // DRAM address does not affect PI page phase.
            device: PiDeviceAddress::RomOffset(0x1000),
            len: match build {
                Ipl3Build::Cic6103Or7103 | Ipl3Build::Alternate6103 | Ipl3Build::Cic6106Or7106 => {
                    PAYLOAD + 4
                }
                _ => PAYLOAD,
            },
        };
        let deadline = RcpPiTiming.completion_latency(request, timing).get();
        let poll = self.poll_instructions + IO + 1;
        let copy = deadline.div_ceil(poll) * poll;
        // One load interlock per word, one 16-byte D-cache refill per four words.
        let checksum = self.checksum_instructions + WORDS + WORDS / 4 * 40;
        let extra = if build == Ipl3Build::Cic6105Or7105 {
            WORDS * UNCACHED
        } else {
            2 * 1024 * 3 // Both SP banks, three instructions per store.
        };
        sp + setup + copy + checksum + extra
    }
}

pub(super) fn entry_count(build: Ipl3Build, header: [u8; 4], diagnostic: Option<u32>) -> u32 {
    diagnostic.unwrap_or_else(|| {
        BootWork::measured(build).map_or(0, |work| {
            u32::try_from(work.elapsed(build, header) / 2).expect("boot Count fits u32")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Ipl3Build::*;

    const RETAIL: [u8; 4] = [0x80, 0x37, 0x12, 0x40];

    #[test]
    fn measured_builds_use_the_frozen_elapsed_ticks() {
        for (build, ticks) in [
            (Cic6101, 22_600_869),
            (Cic6102Or7101, 22_602_297),
            (Cic6103Or7103, 22_666_653),
            (Alternate6103, 22_666_653),
            (Cic6105Or7105, 28_370_606),
            (Cic6106Or7106, 22_684_907),
        ] {
            assert_eq!(entry_count(build, RETAIL, None), ticks, "{build:?}");
        }
    }

    #[test]
    fn diagnostic_zero_and_unmeasured_builds_stay_distinct() {
        assert_eq!(entry_count(Cic6101, RETAIL, Some(0)), 0);
        assert_eq!(entry_count(Unrecognized, RETAIL, Some(7)), 7);
        for build in [
            Unrecognized,
            Cic7102,
            Alternate6102,
            FlatHeader,
            PiStub,
            PiStubAlt,
        ] {
            assert_eq!(entry_count(build, RETAIL, None), 0);
        }
    }

    #[test]
    fn pi_pulse_width_changes_the_deadline_once() {
        let mut slower = RETAIL;
        slower[2] += 1;
        let delta =
            entry_count(Cic6102Or7101, slower, None) - entry_count(Cic6102Or7101, RETAIL, None);
        assert!(delta.abs_diff(393_216) < 20);
    }
}
