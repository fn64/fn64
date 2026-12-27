//! PI Domain 2 for deterministic capture: the live FlashRAM command engine and
//! PI save storage, with no host state, deadlines taken from the caller.
use super::*;
use crate::si::BootDeviceProfile;
use fn64_runtime::{InMemoryRom, InMemorySaveStorage, PiDma, SaveStorage, SaveType};

#[derive(Debug, thiserror::Error)]
pub enum BootDom2Error {
    #[error("capture has no Domain-2 device for {0:?}")]
    NoDevice(Option<SaveType>),
    #[error("FlashRAM command {command:#010x} is not modeled")]
    UnknownFlashCommand { command: u32 },
    #[error("FlashRAM command {command:#010x} written under the banked-SRAM profile")]
    CommandWithoutFlash { command: u32 },
    #[error("Domain-2 transfer of {len:#x} bytes exceeds the {device_len:#x}-byte device")]
    TransferTooLong { len: usize, device_len: usize },
}

/// The save device of one capture run, erased to a caller-chosen byte.
pub struct BootCaptureDom2 {
    /// Present when the profile's device is FlashRAM, absent for banked SRAM.
    flash: Option<FlashState>,
    pi: PiDma<InMemoryRom>,
    device_len: usize,
    contents_read: bool,
}

impl BootCaptureDom2 {
    pub fn new(profile: BootDeviceProfile, fill: u8) -> Result<Self, BootDom2Error> {
        let save = profile.save_type();
        let (save, flash) = match save {
            Some(SaveType::FlashRam) => (SaveType::FlashRam, Some(FlashState::default())),
            Some(SaveType::SramBanked) => (SaveType::SramBanked, None),
            other => return Err(BootDom2Error::NoDevice(other)),
        };
        let device_len = save.byte_len();
        let mut storage = InMemorySaveStorage::new(device_len);
        storage.write_from(0, &vec![fill; device_len]);
        let mut pi = PiDma::new(InMemoryRom::new(Vec::new()));
        pi.set_save(Box::new(storage));
        Ok(Self {
            flash,
            pi,
            device_len,
            contents_read: false,
        })
    }

    /// Whether any result so far depended on the save contents.
    pub fn contents_read(&self) -> bool {
        self.contents_read
    }

    pub fn read_word(&mut self, now: Cycles, offset: u32) -> u32 {
        self.settle(now);
        match &self.flash {
            Some(flash) => {
                let (word, array_offset) = flash.bus_read_word(&mut self.pi, offset);
                self.contents_read |= array_offset.is_some();
                word
            }
            None => {
                let mut bytes = [0; 4];
                self.pi.sram_read_into(offset, &mut bytes);
                self.contents_read = true;
                u32::from_be_bytes(bytes)
            }
        }
    }

    pub fn write_word(&mut self, now: Cycles, offset: u32, value: u32) -> Result<(), BootDom2Error> {
        self.settle(now);
        match &mut self.flash {
            Some(flash) => flash
                .bus_store_word(now, offset, value)
                .map_err(|UnknownFlashCommand(command)| BootDom2Error::UnknownFlashCommand {
                    command,
                }),
            // SRAM decodes the command register as an alias of its own bytes,
            // which would answer a FlashRAM probe with the command itself.
            None if offset == FLASH_COMMAND_REGISTER_OFFSET
                && FlashCommand::decode(value).is_ok() =>
            {
                Err(BootDom2Error::CommandWithoutFlash { command: value })
            }
            None => {
                self.pi.sram_write_from(offset, &value.to_be_bytes());
                Ok(())
            }
        }
    }

    /// A device-to-RDRAM transfer: `buf` is what the bus carries.
    pub fn read_dma(
        &mut self,
        now: Cycles,
        offset: u32,
        buf: &mut [u8],
    ) -> Result<(), BootDom2Error> {
        self.check_len(buf.len())?;
        self.settle(now);
        match &self.flash {
            Some(flash) => {
                self.contents_read |= flash.bus_fill(&mut self.pi, offset, buf).is_some();
            }
            None => {
                self.pi.sram_read_into(offset, buf);
                self.contents_read = true;
            }
        }
        Ok(())
    }

    /// An RDRAM-to-device transfer of `data`, in logical byte order.
    pub fn write_dma(
        &mut self,
        now: Cycles,
        offset: u32,
        data: &[u8],
    ) -> Result<(), BootDom2Error> {
        self.check_len(data.len())?;
        self.settle(now);
        match &mut self.flash {
            Some(flash) => flash.bus_accept(offset, data),
            None => self.pi.sram_write_from(offset, data),
        }
        Ok(())
    }

    fn check_len(&self, len: usize) -> Result<(), BootDom2Error> {
        if len > self.device_len {
            return Err(BootDom2Error::TransferTooLong {
                len,
                device_len: self.device_len,
            });
        }
        Ok(())
    }

    fn settle(&mut self, now: Cycles) {
        let Some(flash) = &mut self.flash else {
            return;
        };
        if let Some(event) = flash.settle_at_with_pi_dma(now, &mut self.pi) {
            // Programming ANDs the page into the array, and its status says
            // whether the result matches, so it depends on the contents.
            self.contents_read |= event.operation == fn64_runtime::SaveOperationKind::Write;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CIR: u32 = FLASH_COMMAND_REGISTER_OFFSET;

    fn device(flash: bool, fill: u8) -> BootCaptureDom2 {
        let save = if flash {
            SaveType::FlashRam
        } else {
            SaveType::SramBanked
        };
        BootCaptureDom2::new(BootDeviceProfile::for_cartridge_save(Some(save)), fill).unwrap()
    }

    #[test]
    fn sram_answers_its_fill_reads_back_stores_and_refuses_a_flash_command() {
        let mut sram = device(false, 0x5a);
        let now = Cycles::new(0);
        sram.write_word(now, 4, 0x1234_5678).unwrap();
        assert!(!sram.contents_read());
        assert_eq!(sram.read_word(now, 0), 0x5a5a_5a5a);
        assert_eq!(sram.read_word(now, 4), 0x1234_5678);
        assert!(sram.contents_read());
        assert!(matches!(
            sram.write_word(now, CIR, 0xe100_0000),
            Err(BootDom2Error::CommandWithoutFlash {
                command: 0xe100_0000
            })
        ));
        let mut long = vec![0; 32 * 1024 + 2];
        assert!(matches!(
            sram.read_dma(now, 0, &mut long),
            Err(BootDom2Error::TransferTooLong { .. })
        ));
    }

    #[test]
    fn flash_identity_and_status_do_not_count_as_reading_the_contents() {
        let mut flash = device(true, 0xff);
        let now = Cycles::new(0);
        flash.write_word(now, CIR, 0xe100_0000).unwrap();
        assert_eq!(flash.read_word(now, 0), FLASH_TYPE_1MBIT);
        assert_eq!(flash.read_word(now, 4), FLASH_MAKER_MACRONIX_C);
        flash.write_word(now, CIR, 0xd200_0000).unwrap();
        assert_ne!(flash.read_word(now, 0), 0);
        assert_eq!(flash.read_word(now, 1), flash.read_word(now, 0));
        assert!(!flash.contents_read());
        flash.write_word(now, CIR, 0xf000_0000).unwrap();
        assert_eq!(flash.read_word(now, 0), 0xffff_ffff);
        assert!(flash.contents_read());
        assert!(matches!(
            flash.write_word(now, CIR, 0x0100_0000),
            Err(BootDom2Error::UnknownFlashCommand {
                command: 0x0100_0000
            })
        ));
    }

    #[test]
    fn programming_flash_depends_on_the_contents() {
        let mut flash = device(true, 0x5a);
        let start = Cycles::new(0);
        flash.write_word(start, CIR, 0xb400_0000).unwrap();
        flash.write_dma(start, 0, &[0xa5; 128]).unwrap();
        flash.write_word(start, CIR, 0xa500_0000).unwrap();
        assert!(!flash.contents_read());
        let later = Cycles::new(1 << 40);
        // 0xa5 programmed over 0x5a clears every bit: the program fails.
        assert_eq!(
            flash.read_word(later, 0) as u8 & FLASH_STATUS_PROGRAM_OK,
            0
        );
        assert!(flash.contents_read());
    }
}
