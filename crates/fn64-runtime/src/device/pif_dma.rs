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

    /// DMA recognizes only the Joybus and challenge bits (ambiguity §68).
    pub fn store(
        &mut self,
        pif_ram: &mut [u8; 64],
        bytes: &[u8; 64],
        _now: Cycles,
    ) -> Result<(), DeviceFault> {
        let command = bytes[63] & (PIF_COMMAND_CONFIGURE_JOYBUS | PIF_COMMAND_CIC_CHALLENGE);
        pif_ram.copy_from_slice(bytes);
        pif_ram[63] = command;
        if command & PIF_COMMAND_CIC_CHALLENGE != 0 {
            // The challenge response is not a Joybus frame.
            self.joybus_frame_configured = false;
        } else if command & PIF_COMMAND_CONFIGURE_JOYBUS != 0 {
            self.joybus_frame_configured = true;
            pif_ram[63] &= !PIF_COMMAND_CONFIGURE_JOYBUS;
        }
        Ok(())
    }
}
