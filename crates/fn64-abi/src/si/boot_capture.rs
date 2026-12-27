//! Synchronous SI for deterministic capture, without live poll or save access.
use super::*;
use fn64_runtime::{Executor, InMemoryRom, PiDma, PortState, SaveType};

/// Fixed unoverridden device configuration of the runtime and V1 capture.
/// This describes a boot session's inferred cartridge save hardware and
/// controller port population.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootDeviceProfile {
    save_type: Option<SaveType>,
    ports: [PortState; 4],
}

impl BootDeviceProfile {
    pub fn for_cartridge_save(save_type: Option<SaveType>) -> Self {
        let controllers = fn64_runtime::PifModel::default();
        Self {
            save_type,
            ports: std::array::from_fn(|port| controllers.port_state(port)),
        }
    }

    pub fn save_type(self) -> Option<SaveType> {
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
    save_type: Option<SaveType>,
    executor: Box<Executor>,
    pi: PiDma<InMemoryRom>,
}

impl BootCapturePif {
    pub fn new(profile: BootDeviceProfile) -> Result<Self, BootPifError> {
        // Controller Pak is attached on a controller port (handled via `ports` below
        // or explicitly refused here). EEPROM cartridges are allowed to boot and poll
        // controllers deterministically; `execute_with_port0` refuses only frames that
        // actually issue a channel-4 EEPROM Joybus command.
        if let Some(save @ SaveType::ControllerPak) = profile.save_type {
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
            save_type: profile.save_type,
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
        if control & PIF_CONTROL_CIC6105_CHALLENGE == 0 {
            if let Some(save @ (SaveType::Eeprom4k | SaveType::Eeprom16k)) = self.save_type {
                if frame_targets_eeprom_channel(ram) {
                    return Err(BootPifError::MissingStorage(save));
                }
            }
        }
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

/// True when a preflight-validated Joybus frame contains an executable command
/// on channel `EEPROM_CHANNEL` (channel 4). Skips, resets, dummy bytes, and
/// frames ending before channel 4 return false.
fn frame_targets_eeprom_channel(pif_ram: &[u8; 64]) -> bool {
    let mut port = 0usize;
    let mut cursor = 0usize;
    while cursor < PIF_CONTROLLER_CONTROL && port < PIF_JOYBUS_CHANNELS {
        match decode_pif_step(pif_ram, cursor) {
            Ok(PifWalkStep::SkipChannel { next } | PifWalkStep::ResetChannel { next }) => {
                port += 1;
                cursor = next;
            }
            Ok(PifWalkStep::Dummy) => cursor += 1,
            Ok(PifWalkStep::End) | Err(_) => return false,
            Ok(PifWalkStep::Command(header)) => {
                if port == EEPROM_CHANNEL {
                    return true;
                }
                port += 1;
                cursor = header.next;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_boot_profiles_ignore_live_input_and_require_backed_devices() {
        let mut profile = BootDeviceProfile::for_cartridge_save(Some(SaveType::SramBanked));
        assert_eq!(profile.save_type, Some(SaveType::SramBanked));
        assert_eq!(
            BootDeviceProfile::for_cartridge_save(Some(SaveType::FlashRam)).save_type,
            Some(SaveType::FlashRam)
        );
        assert_eq!(BootDeviceProfile::for_cartridge_save(None).save_type, None);
        assert!(BootCapturePif::new(BootDeviceProfile::for_cartridge_save(None)).is_ok());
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
            let mut pif =
                BootCapturePif::new(BootDeviceProfile::for_cartridge_save(None)).unwrap();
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
        let pak_profile = BootDeviceProfile::for_cartridge_save(Some(SaveType::ControllerPak));
        assert!(matches!(
            BootCapturePif::new(pak_profile),
            Err(BootPifError::MissingStorage(SaveType::ControllerPak))
        ));
        let mut pif =
            BootCapturePif::new(BootDeviceProfile::for_cartridge_save(Some(SaveType::SramBanked)))
                .unwrap();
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
    fn boot_pif_eeprom_profile_allows_controller_polls_and_refuses_channel_4_commands() {
        let _guard = ControllerReadOverride::install([true; 4], |_| panic!("live input sampled"));
        let now = Cycles::new(0);
        for save_type in [SaveType::Eeprom4k, SaveType::Eeprom16k] {
            let mut pif =
                BootCapturePif::new(BootDeviceProfile::for_cartridge_save(Some(save_type)))
                    .expect("EEPROM profile must construct cleanly for controller polls");

            // 1. Controller-only read on ports 0..1 ending before channel 4 succeeds.
            let mut ctrl_frame = [0xff; 64];
            ctrl_frame[..3].copy_from_slice(&[1, 4, 1]);
            ctrl_frame[7..10].copy_from_slice(&[1, 4, 1]);
            ctrl_frame[14] = 0xfe;
            ctrl_frame[63] = 0;
            pif.execute_with_port0(now, &mut ctrl_frame, [0x80, 0x00, 0x01, 0x02])
                .expect("controller-only Joybus poll must succeed under EEPROM profile");
            assert_eq!(ctrl_frame[3..7], [0x80, 0x00, 0x01, 0x02]);
            assert_eq!(ctrl_frame[8], 0x84);

            // 2. Controller-only status on ports 0..3 with channel 4 skipped (`0x00`) succeeds.
            let mut skip_ch4 = [0; 64];
            for port in 0..4usize {
                skip_ch4[port * 6..][..6].copy_from_slice(&[1, 3, 0x00, 0xaa, 0xbb, 0xcc]);
            }
            skip_ch4[24] = 0x00; // skip channel 4
            skip_ch4[25] = 0xfe;
            pif.execute(now, &mut skip_ch4)
                .expect("skipping channel 4 must succeed under EEPROM profile");
            assert_eq!(skip_ch4[3..6], [0x05, 0x00, 0x00]);
            for port in 1..4 {
                assert_eq!(skip_ch4[port * 6 + 1], 0x83);
            }

            // 3. CIC-6105 challenge succeeds under EEPROM profile.
            let mut challenge = [0; 64];
            challenge[63] = PIF_CONTROL_CIC6105_CHALLENGE;
            pif.execute(now, &mut challenge)
                .expect("CIC-6105 challenge must succeed under EEPROM profile");
            assert_ne!(challenge[0x30..0x3f], [0; 15]);

            // 4. Actual channel-4 EEPROM commands (probe 0x00/0xFF, read 0x04, write 0x05)
            // fail closed with MissingStorage(save_type) without mutating PIF RAM.
            let eeprom_packets: [&[u8]; 4] = [
                &[0, 0, 0, 0, 1, 3, 0x00, 0xff, 0xff, 0xff, 0xfe],
                &[0, 0, 0, 0, 1, 3, 0xff, 0xff, 0xff, 0xff, 0xfe],
                &[0, 0, 0, 0, 2, 8, 0x04, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0xfe],
                &[0, 0, 0, 0, 10, 1, 0x05, 0x00, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0xfe],
            ];
            for packet in eeprom_packets {
                let mut frame = [0; 64];
                frame[..packet.len()].copy_from_slice(packet);
                let before = frame;
                let err = pif
                    .execute(now, &mut frame)
                    .expect_err("channel-4 EEPROM command must fail closed");
                assert!(
                    matches!(err, BootPifError::MissingStorage(s) if s == save_type),
                    "expected MissingStorage({save_type:?}), got {err:?}"
                );
                assert_eq!(frame, before, "rejected EEPROM frame must not mutate PIF RAM");
            }
        }
    }

    #[test]
    fn boot_pif_answers_each_read_and_drops_the_frame_for_a_challenge() {
        let mut pif =
            BootCapturePif::new(BootDeviceProfile::for_cartridge_save(Some(SaveType::FlashRam)))
                .unwrap();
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
        let profile = BootDeviceProfile::for_cartridge_save(Some(SaveType::SramBanked));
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
