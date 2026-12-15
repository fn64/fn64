use super::*;

/// SI DMA configuration shared by the timed fabric and synchronous boot capture.
/// See n64brew PIF-NUS "Joybus frame" and ISC ares PIF::intA/joyRun.
#[derive(Clone, Copy, Debug, Default)]
pub struct PifDmaLatch {
    /// A 64-byte write carrying command bit 0x01 made the PIF parse PIF RAM
    /// as a Joybus frame, so every later read DMA runs it. A later write
    /// without the bit keeps that parse (ares keeps its channel offsets); fn64
    /// re-walks current PIF RAM instead of replaying offsets, so a CIC
    /// challenge write (0x02), whose response is not a Joybus frame, drops it.
    pub(super) joybus_frame_configured: bool,
}

impl PifDmaLatch {
    pub fn runs_pif(self, kind: SiDmaKind, pif_ram: &[u8; 64]) -> bool {
        match kind {
            SiDmaKind::DramToPif => false,
            SiDmaKind::PifToDram => {
                pif_ram[63] & PIF_COMMAND_CIC_CHALLENGE != 0 || self.joybus_frame_configured
            }
            SiDmaKind::ControllerQuery | SiDmaKind::ControllerRead => true,
        }
    }

    /// Reject DMA-only control faults before changing either RAM or the latch.
    pub fn store(
        &mut self,
        pif_ram: &mut [u8; 64],
        bytes: &[u8; 64],
        now: Cycles,
    ) -> Result<(), DeviceFault> {
        let command = bytes[63];
        // Boot-sequence commands (0x08 terminate, 0x10/0x20/0x40
        // checksum handshake) are admitted only as the direct
        // CPU store path models them; a DMA carrying them is
        // not modeled and must not be silently copied.
        if command & !(PIF_COMMAND_CONFIGURE_JOYBUS | PIF_COMMAND_CIC_CHALLENGE) != 0 {
            crate::record_unsupported_event(
                crate::UnsupportedSubsystem::Runtime,
                "runtime.device.dma-pif-control",
                format!("SI DMA write PIF control byte {command:#04x} is not admitted"),
                Some(now),
                crate::UnsupportedDisposition::ReturnedError,
            );
            return Err(DeviceFault::UnsupportedPifControl { control: command });
        }
        pif_ram.copy_from_slice(bytes);
        if command & PIF_COMMAND_CIC_CHALLENGE != 0 {
            // The challenge response is not a Joybus frame.
            // A combined 0x03 keeps both bits so the read
            // reaches the executor's unsupported-combination
            // trap instead of answering as a plain 0x02.
            self.joybus_frame_configured = false;
        } else if command & PIF_COMMAND_CONFIGURE_JOYBUS != 0 {
            self.joybus_frame_configured = true;
            pif_ram[63] &= !PIF_COMMAND_CONFIGURE_JOYBUS;
        }
        Ok(())
    }
}
