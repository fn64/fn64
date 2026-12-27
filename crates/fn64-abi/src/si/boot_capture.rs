//! Synchronous SI for deterministic capture, without live poll or save access.
use super::*;
use fn64_runtime::{Executor, InMemoryRom, PiDma, PortState, SaveType};

/// Fixed unoverridden device configuration of the runtime and V1 capture.
/// This describes a boot session, not the physical cartridge’s save hardware.
#[derive(Clone, Copy, Debug)]
pub struct BootDeviceProfile {
    save_type: SaveType,
    ports: [PortState; 4],
}

impl BootDeviceProfile {
    pub fn neutral_v1(flash_bindings_empty: bool) -> Self {
        let controllers = fn64_runtime::PifModel::default();
        Self {
            save_type: if flash_bindings_empty {
                SaveType::SramBanked
            } else {
                SaveType::FlashRam
            },
            ports: std::array::from_fn(|port| controllers.port_state(port)),
        }
    }

    pub fn save_type(self) -> SaveType {
        self.save_type
    }

    pub fn driven_ports(self) -> [bool; 4] {
        self.ports.map(|port| port != PortState::Absent)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BootPifError {
    #[error("PIF capture has no backing store for {0:?}")]
    MissingStorage(SaveType),
    #[error("PIF capture has no backing for channel {port} device {device:?}")]
    MissingDevice { port: usize, device: PortState },
    #[error("unsupported combined PIF control {0:#04x}")]
    CombinedControl(u8),
    #[error("malformed PIF command at byte {cursor}")]
    MalformedFrame { cursor: usize },
    #[error("unsupported PIF command {command:#04x} on channel {port} with tx={tx} rx={rx}")]
    UnsupportedCommand {
        port: usize,
        command: u8,
        tx: u8,
        rx: u8,
    },
    #[error("invalid PIF accessory address CRC on channel {port}")]
    AccessoryCrc { port: usize },
}

/// A fresh runtime controller configuration, isolated from host input and saves.
pub struct BootCapturePif {
    executor: Box<Executor>,
    pi: PiDma<InMemoryRom>,
}

impl BootCapturePif {
    pub fn new(profile: BootDeviceProfile) -> Result<Self, BootPifError> {
        let save = profile.save_type;
        // Only PI-domain profiles establish that no Joybus EEPROM is attached.
        if !matches!(save, SaveType::SramBanked | SaveType::FlashRam) {
            return Err(BootPifError::MissingStorage(save));
        }
        let mut executor = Box::new(Executor::new());
        for (port, device) in profile.ports.into_iter().enumerate() {
            if !matches!(
                device,
                PortState::Absent | PortState::StandardControllerNoPak
            ) {
                return Err(BootPifError::MissingDevice { port, device });
            }
            executor.set_controller_port_state(port, device);
        }
        Ok(Self {
            executor,
            pi: PiDma::new(InMemoryRom::new(Vec::new())),
        })
    }

    /// Run the same command walker as a timed SI read with neutral port-0
    /// input (`[0; 4]`). Reject guest packet errors the live executor would
    /// flag or drop, before any response mutation.
    pub fn execute(&mut self, now: Cycles, ram: &mut [u8; 64]) -> Result<(), BootPifError> {
        self.execute_with_port0(now, ram, [0; 4])
    }

    /// Run the same command walker as a timed SI read, supplying an explicit
    /// deterministic four-byte Joybus response (`[button_hi, button_lo, stick_x,
    /// stick_y]`) for controller port 0 `cmd 0x01` reads. Host live input is
    /// still ignored and unbacked devices/malformed packets still fail closed.
    pub fn execute_with_port0(
        &mut self,
        now: Cycles,
        ram: &mut [u8; 64],
        port0: [u8; 4],
    ) -> Result<(), BootPifError> {
        let control = ram[PIF_CONTROLLER_CONTROL];
        if control & PIF_CONTROL_CIC6105_CHALLENGE != 0 && !matches!(control, 2 | 3)
        {
            return Err(BootPifError::CombinedControl(control));
        }
        let input = PifInput::BootCapture { port0 };
        preflight_frame(ram, |port| self.executor.pif().port_state(port), input)?;
        execute_pif_commands(
            now,
            ram,
            &mut self.executor,
            &mut self.pi,
            &mut PifExecutionObservations::default(),
            input,
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_boot_profiles_ignore_live_input_and_require_backed_devices() {
        let mut profile = BootDeviceProfile::neutral_v1(true);
        assert_eq!(profile.save_type, SaveType::SramBanked);
        assert_eq!(
            BootDeviceProfile::neutral_v1(false).save_type,
            SaveType::FlashRam
        );
        assert_eq!(profile.driven_ports(), [true, false, false, false]);
        let _guard = ControllerReadOverride::install([true; 4], |_| panic!("live input sampled"));
        let mut pif = BootCapturePif::new(profile).unwrap();
        let mut frame = [0xff; 64];
        frame[..3].copy_from_slice(&[1, 4, 1]);
        frame[7..10].copy_from_slice(&[1, 4, 1]);
        frame[14] = 0xfe;
        frame[63] = 0;
        pif.execute(Cycles::new(0), &mut frame).unwrap();
        assert_eq!(frame[3..7], [0; 4]);
        assert_eq!(frame[8], 0x84);
        profile.ports[0] = PortState::StandardControllerControllerPak;
        assert!(matches!(
            BootCapturePif::new(profile),
            Err(BootPifError::MissingDevice { port: 0, .. })
        ));
    }

    #[test]
    fn boot_pif_status_marks_absent_ports_without_touching_their_payload() {
        for command in [0x00, 0xff] {
            let mut pif = BootCapturePif::new(BootDeviceProfile::neutral_v1(true)).unwrap();
            let mut frame = [0; 64];
            for port in 0..4u8 {
                let marker = 0xa1 + port * 0x10;
                frame[usize::from(port) * 6..][..6]
                    .copy_from_slice(&[1, 3, command, marker, marker + 1, marker + 2]);
            }
            frame[24] = 0xfe;
            let mut expected = frame;
            expected[3..6].copy_from_slice(&[0x05, 0x00, 0x00]);
            for port in 1..4 {
                expected[port * 6 + 1] = 0x83;
            }
            for _ in 0..2 {
                pif.execute(Cycles::new(0), &mut frame).unwrap();
                assert_eq!(frame, expected, "command {command:#04x}");
            }
        }
    }

    #[test]
    fn boot_pif_refuses_missing_storage_and_invalid_packets() {
        for save_type in [
            SaveType::Eeprom4k,
            SaveType::Eeprom16k,
            SaveType::ControllerPak,
        ] {
            let profile = BootDeviceProfile {
                save_type,
                ..BootDeviceProfile::neutral_v1(true)
            };
            assert!(matches!(
                BootCapturePif::new(profile),
                Err(BootPifError::MissingStorage(s)) if s == save_type
            ));
        }
        let mut pif = BootCapturePif::new(BootDeviceProfile::neutral_v1(true)).unwrap();
        for header in [[1, 3, 0x77], [1, 63, 1], [3, 33, 2]] {
            let mut frame = [0; 64];
            frame[..3].copy_from_slice(&header);
            frame[4] = 1;
            let before = frame;
            assert!(pif.execute(Cycles::new(0), &mut frame).is_err());
            assert_eq!(frame, before);
        }
    }

    #[test]
    fn boot_pif_answers_each_read_and_drops_the_frame_for_a_challenge() {
        let mut pif = BootCapturePif::new(BootDeviceProfile::neutral_v1(false)).unwrap();
        let mut latch = fn64_runtime::device::PifDmaLatch::default();
        let mut ram = [0; 64];
        let mut frame = [0; 64];
        frame[..8].copy_from_slice(&[1, 4, 1, 0xff, 0xff, 0xff, 0xff, 0xfe]);
        let now = Cycles::new(0);
        let read = fn64_runtime::SiDmaKind::PifToDram;
        for command in [1, 0] {
            frame[63] = command;
            latch.store(&mut ram, &frame, now).unwrap();
            assert_eq!(ram[63], 0);
            assert_eq!(ram[3], 0xff);
            for _ in 0..2 {
                ram[3] = 0xff;
                assert!(latch.runs_pif(read, &ram));
                pif.execute(now, &mut ram).unwrap();
                assert_eq!(ram[3..7], [0; 4]);
            }
        }
        frame[63] = 2;
        latch.store(&mut ram, &frame, now).unwrap();
        assert!(latch.runs_pif(read, &ram));
        pif.execute(now, &mut ram).unwrap();
        assert_ne!(ram[0x30..0x3f], [0; 15]);
        assert!(!latch.runs_pif(read, &ram));
        let challenge = ram;
        frame[63] = 3;
        latch.store(&mut ram, &frame, now).unwrap();
        pif.execute(now, &mut ram).unwrap();
        assert_eq!(ram, challenge);
        assert!(!latch.runs_pif(read, &ram));
        ram[63] = 6;
        assert!(matches!(
            pif.execute(now, &mut ram),
            Err(BootPifError::CombinedControl(6))
        ));
    }

    #[test]
    fn boot_pif_execute_with_port0_delivers_deterministic_buttons_and_ignores_live_input() {
        let profile = BootDeviceProfile::neutral_v1(true);
        let _guard = ControllerReadOverride::install([true; 4], |_| panic!("live input sampled"));
        let mut pif = BootCapturePif::new(profile).unwrap();
        let now = Cycles::new(0);
        for port0 in [[0x10, 0x00, 0, 0], [0x80, 0x00, 0, 0], [0x40, 0x00, 0, 0], [0; 4]] {
            let mut frame = [0xff; 64];
            frame[..3].copy_from_slice(&[1, 4, 1]);
            frame[7..10].copy_from_slice(&[1, 4, 1]);
            frame[14] = 0xfe;
            frame[63] = 0;
            pif.execute_with_port0(now, &mut frame, port0).unwrap();
            assert_eq!(frame[3..7], port0);
            assert_eq!(frame[8], 0x84, "absent port 1 must stay marked absent");
        }
    }
}
