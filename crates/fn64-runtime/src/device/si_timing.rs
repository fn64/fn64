//! Hardware Joybus wire-time and SI/PIF DMA latency model.
//!
//! ## Provenance
//!
//! - **n64brew.dev `Serial_Interface` (`RD64B`, `WR64B`)**: `WR64B` transfers
//!   64 bytes over the RCP-to-PIF serial link without executing Joybus
//!   handshakes; `RD64B` stalls until the PIF finishes any pending Joybus
//!   handshakes or CIC challenge before streaming the 64-byte reply back to
//!   RDRAM.
//! - **n64brew.dev `PIF-NUS` ("Joybus frame") & `Joybus_Protocol`**: Joybus
//!   uses 4 us per data bit (32 us/byte), a 3 us console stop bit, a 4 us
//!   device stop bit, and a 1 ms low pulse for `0xFD` channel reset. Combined
//!   with turnaround/inter-channel gaps, a standard 1-byte TX / 4-byte RX
//!   (`0x01`) pad read takes ~174 us on the wire.
//! - **ISC `ares` (`n64/si`, `n64/pif`)**: 64-byte SI-to-PIF DMA serialization
//!   overhead (~4,000 RCP cycles at 62.5 MHz = 64 us = 6,000 VR4300 master
//!   cycles at 93.75 MHz) plus PIF MCU frame-dispatch overhead on `RD64B`.
//! - **libultra manual (`osContStartReadData`) & `docs/timing-invariants.toml`**:
//!   steady-state `si.read_latency` envelope `[150.0, 3000.0] us` for Joybus
//!   reads (`0xFD` resets can exceed 3 ms).

use super::{
    Cycles, PifDmaLatch, SiDmaKind, CPU_CLOCK_HZ, PIF_COMMAND_CIC_CHALLENGE,
};

/// Command-block length in PIF RAM: bytes `0..63` hold Joybus channels, while
/// byte `63` is the PIF control/status byte (`n64brew.dev PIF-NUS`).
const PIF_COMMAND_BLOCK_LEN: usize = 63;
const PIF_CONTROL_BYTE_OFFSET: usize = 63;

/// Base 64-byte SI <-> PIF serial DMA transfer overhead in microseconds
/// (`4,000` RCP cycles at 62.5 MHz = `64 us` = `6,000` VR4300 master cycles).
pub(crate) const SI_DMA_BASE_US: u64 = 64;

/// PIF-NUS MCU frame-scan and Joybus dispatch overhead on a PIF-executing read.
const PIF_JOYBUS_DISPATCH_US: u64 = 100;

/// PIF-NUS <-> CIC-NUS-6105 15-byte challenge-response exchange overhead.
const PIF_CIC_CHALLENGE_US: u64 = 240;

/// Joybus open-drain wire timing (`n64brew.dev Joybus_Protocol`):
/// 4 us per bit -> 32 us per byte, 3 us console stop bit, 4 us device stop bit,
/// 7 us turnaround/inter-channel gap (174 us total for a `tx=1, rx=4` pad read),
/// and 1,000 us (1 ms) low reset pulse for `0xFD`.
const JOYBUS_US_PER_BYTE: u64 = 32;
const JOYBUS_CONSOLE_STOP_US: u64 = 3;
const JOYBUS_DEVICE_STOP_US: u64 = 4;
const JOYBUS_CHANNEL_GAP_US: u64 = 7;
const JOYBUS_CHANNEL_RESET_US: u64 = 1_000;

/// Convert microseconds to VR4300 master cycles (`93.75 MHz = 375 / 4` cycles/us),
/// rounding up so no transfer completes early. Exact for every multiple of 4 us.
pub(crate) const fn master_cycles_from_us(us: u64) -> u64 {
    const CYCLES_PER_4US: u64 = CPU_CLOCK_HZ / 250_000;
    const _: () = assert!(
        CPU_CLOCK_HZ % 250_000 == 0,
        "CPU_CLOCK_HZ must be an exact multiple of 250 kHz"
    );
    (us * CYCLES_PER_4US).div_ceil(4)
}

/// Base 64-byte SI DMA latency in VR4300 master cycles (`64 us = 6,000` cycles).
#[cfg(test)]
pub(crate) const SI_DMA_BASE_CYCLES: Cycles = Cycles::new(master_cycles_from_us(SI_DMA_BASE_US));

const fn joybus_channel_wire_us(tx_size: u64, rx_size: u64) -> u64 {
    let data_us = (tx_size + rx_size) * JOYBUS_US_PER_BYTE;
    let stop_us = if rx_size > 0 {
        JOYBUS_CONSOLE_STOP_US + JOYBUS_DEVICE_STOP_US
    } else {
        JOYBUS_CONSOLE_STOP_US
    };
    data_us + stop_us + JOYBUS_CHANNEL_GAP_US
}

/// Walk the 63-byte PIF RAM Joybus command block (mirroring `n64brew.dev PIF-NUS`
/// and `fn64-abi/src/si/mod.rs`'s `decode_pif_step`) and accumulate total
/// on-wire Joybus time in microseconds.
pub(crate) fn joybus_frame_wire_us(pif_ram: &[u8; 64]) -> u64 {
    let command_block = &pif_ram[..PIF_COMMAND_BLOCK_LEN];
    let mut cursor = 0usize;
    let mut wire_us = 0u64;
    while cursor < PIF_COMMAND_BLOCK_LEN {
        let raw_tx = command_block[cursor];
        match raw_tx {
            0x00 | 0x80 | 0xFF => {
                // Skip channel (`0x00`/`0x80`) or dummy padding byte (`0xFF`).
                cursor += 1;
            }
            0xFD => {
                // Channel reset: pull Joybus line low for 1 ms.
                wire_us += JOYBUS_CHANNEL_RESET_US;
                cursor += 1;
            }
            0xFE => break,
            _ => {
                let Some(&raw_rx) = command_block.get(cursor + 1) else {
                    break;
                };
                if raw_rx == 0xFE {
                    break;
                }
                let tx_size = usize::from(raw_tx & 0x3F);
                let rx_size = usize::from(raw_rx & 0x3F);
                let next = cursor + 2 + tx_size + rx_size;
                if next > PIF_COMMAND_BLOCK_LEN {
                    // Malformed/overrunning command block; execution traps at
                    // the scheduled deadline.
                    break;
                }
                wire_us += joybus_channel_wire_us(tx_size as u64, rx_size as u64);
                cursor = next;
            }
        }
    }
    wire_us
}

/// Deterministic hardware SI DMA completion latency in VR4300 master cycles,
/// derived solely from the transfer kind, PIF RAM command block, and PIF latch.
pub(crate) fn si_dma_hardware_latency(
    kind: SiDmaKind,
    pif_ram: &[u8; 64],
    pif_latch: PifDmaLatch,
) -> Cycles {
    let total_us = match kind {
        SiDmaKind::DramToPif => SI_DMA_BASE_US,
        SiDmaKind::PifToDram => {
            if !pif_latch.runs_pif(kind, pif_ram) {
                SI_DMA_BASE_US
            } else if pif_ram[PIF_CONTROL_BYTE_OFFSET] & PIF_COMMAND_CIC_CHALLENGE != 0 {
                SI_DMA_BASE_US + PIF_CIC_CHALLENGE_US
            } else {
                SI_DMA_BASE_US + PIF_JOYBUS_DISPATCH_US + joybus_frame_wire_us(pif_ram)
            }
        }
        SiDmaKind::ControllerQuery | SiDmaKind::ControllerRead => {
            SI_DMA_BASE_US + PIF_JOYBUS_DISPATCH_US + joybus_frame_wire_us(pif_ram)
        }
    };
    Cycles::new(master_cycles_from_us(total_us))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn four_port_frame(tx: u8, rx: u8, cmd: u8) -> [u8; 64] {
        let mut pif = [0u8; 64];
        let mut cursor = 0usize;
        for _ in 0..4 {
            pif[cursor] = tx;
            pif[cursor + 1] = rx;
            pif[cursor + 2] = cmd;
            cursor += 2 + usize::from(tx) + usize::from(rx);
        }
        pif[cursor] = 0xFE;
        pif
    }

    #[test]
    fn microsecond_conversion_is_exact_on_four_us_boundaries() {
        assert_eq!(master_cycles_from_us(4), 375);
        assert_eq!(master_cycles_from_us(64), 6_000);
        assert_eq!(master_cycles_from_us(100), 9_375);
        assert_eq!(master_cycles_from_us(1_000), 93_750);
    }

    #[test]
    fn single_pad_read_matches_documented_wire_time() {
        let mut pif = [0u8; 64];
        pif[..7].copy_from_slice(&[1, 4, 0x01, 0, 0, 0, 0]);
        pif[7] = 0xFE;
        assert_eq!(joybus_frame_wire_us(&pif), 174);
        let latch = PifDmaLatch {
            joybus_frame_configured: true,
        };
        assert_eq!(
            si_dma_hardware_latency(SiDmaKind::PifToDram, &pif, latch),
            Cycles::new(master_cycles_from_us(64 + 100 + 174))
        );
    }

    #[test]
    fn four_port_query_and_read_stay_within_hardware_envelope() {
        let latch = PifDmaLatch {
            joybus_frame_configured: true,
        };
        let query = four_port_frame(1, 3, 0xFF);
        let read = four_port_frame(1, 4, 0x01);
        assert_eq!(joybus_frame_wire_us(&query), 4 * 142);
        assert_eq!(joybus_frame_wire_us(&read), 4 * 174);
        assert_eq!(
            si_dma_hardware_latency(SiDmaKind::ControllerQuery, &query, latch),
            Cycles::new(master_cycles_from_us(64 + 100 + 4 * 142))
        );
        assert_eq!(
            si_dma_hardware_latency(SiDmaKind::ControllerRead, &read, latch),
            Cycles::new(master_cycles_from_us(64 + 100 + 4 * 174))
        );
    }

    #[test]
    fn wr64b_and_unconfigured_rd64b_use_base_dma_overhead_only() {
        let frame = four_port_frame(1, 4, 0x01);
        let configured = PifDmaLatch {
            joybus_frame_configured: true,
        };
        let unconfigured = PifDmaLatch {
            joybus_frame_configured: false,
        };
        assert_eq!(
            si_dma_hardware_latency(SiDmaKind::DramToPif, &frame, configured),
            SI_DMA_BASE_CYCLES
        );
        assert_eq!(
            si_dma_hardware_latency(SiDmaKind::PifToDram, &frame, unconfigured),
            SI_DMA_BASE_CYCLES
        );
    }

    #[test]
    fn cic_challenge_and_channel_reset_are_modeled_distinctly() {
        let mut cic = [0u8; 64];
        cic[63] = PIF_COMMAND_CIC_CHALLENGE;
        assert_eq!(
            si_dma_hardware_latency(SiDmaKind::PifToDram, &cic, PifDmaLatch::default()),
            Cycles::new(master_cycles_from_us(64 + 240))
        );

        let mut reset = [0u8; 64];
        reset[..5].copy_from_slice(&[0xFD, 0xFD, 0xFD, 0xFD, 0xFE]);
        let latch = PifDmaLatch {
            joybus_frame_configured: true,
        };
        assert_eq!(joybus_frame_wire_us(&reset), 4_000);
        assert_eq!(
            si_dma_hardware_latency(SiDmaKind::PifToDram, &reset, latch),
            Cycles::new(master_cycles_from_us(64 + 100 + 4_000))
        );
    }

    #[test]
    fn malformed_and_empty_frames_never_panic_or_read_control_byte() {
        // Truncated header right at byte 62 must not read byte 63 as raw_rx.
        let mut truncated = [0xFFu8; 64];
        truncated[62] = 1;
        truncated[63] = 0x01;
        assert_eq!(joybus_frame_wire_us(&truncated), 0);

        // Overrunning rx_size stops safely.
        let mut overrun = [0u8; 64];
        overrun[0] = 1;
        overrun[1] = 63;
        assert_eq!(joybus_frame_wire_us(&overrun), 0);

        // Empty configured Joybus frame still charges base + PIF dispatch.
        let mut empty = [0u8; 64];
        empty[0] = 0xFE;
        let latch = PifDmaLatch {
            joybus_frame_configured: true,
        };
        assert_eq!(
            si_dma_hardware_latency(SiDmaKind::PifToDram, &empty, latch),
            Cycles::new(master_cycles_from_us(64 + 100))
        );
    }
}
