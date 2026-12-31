//! Synchronous SI for deterministic capture, without live poll or host save access.
use super::*;
use fn64_runtime::{
    Executor, InMemoryRom, InMemorySaveStorage, PiDma, PortState, SaveOperationKind, SaveStorage,
    SaveType,
};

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

/// A fresh runtime controller and optional Joybus EEPROM configuration,
/// isolated from host input and host save files.
pub struct BootCapturePif {
    executor: Box<Executor>,
    pi: PiDma<InMemoryRom>,
    contents_read: bool,
}

impl BootCapturePif {
    pub fn new(profile: BootDeviceProfile, save_fill: u8) -> Result<Self, BootPifError> {
        // Controller Pak is attached on a controller port (handled via `ports` below
        // or explicitly refused here). EEPROM cartridges receive a fresh,
        // caller-filled in-memory backing store isolated from host files.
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
        let mut pi = PiDma::new(InMemoryRom::new(Vec::new()));
        if let Some(save @ (SaveType::Eeprom4k | SaveType::Eeprom16k)) = profile.save_type {
            let device_len = save.byte_len();
            let mut storage = InMemorySaveStorage::new(device_len);
            storage.write_from(0, &vec![save_fill; device_len]);
            pi.set_save(Box::new(storage));
        }
        Ok(Self {
            executor,
            pi,
            contents_read: false,
        })
    }

    /// Whether any Joybus EEPROM result so far depended on the save contents.
    pub fn contents_read(&self) -> bool {
        self.contents_read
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
            DeferredEepromProbeContext::default(),
        );
        for op in self.pi.take_save_operations() {
            if op.operation == SaveOperationKind::Read {
                self.contents_read = true;
            }
        }
        Ok(())
    }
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
        assert!(BootCapturePif::new(BootDeviceProfile::for_cartridge_save(None), 0xff).is_ok());
        assert_eq!(profile.driven_ports(), [true, false, false, false]);
        let _guard = ControllerReadOverride::install([true; 4], |_| panic!("live input sampled"));
        let mut pif = BootCapturePif::new(profile, 0xff).unwrap();
        let mut frame = [0xff; 64];
        frame[..3].copy_from_slice(&[1, 4, 1]);
        frame[7..10].copy_from_slice(&[1, 4, 1]);
        frame[14] = 0xfe;
        frame[63] = 0;
        pif.execute(Cycles::new(0), &mut frame).unwrap();
        assert_eq!(frame[3..7], [0; 4]);
        assert_eq!(frame[8], 0x84);
        assert!(!pif.contents_read());
        profile.ports[0] = PortState::StandardControllerControllerPak;
        assert!(matches!(
            BootCapturePif::new(profile, 0xff),
            Err(BootPifError::MissingDevice { port: 0, .. })
        ));
    }

    #[test]
    fn boot_pif_status_marks_absent_ports_without_touching_their_payload() {
        for command in [0x00, 0xff] {
            let mut pif =
                BootCapturePif::new(BootDeviceProfile::for_cartridge_save(None), 0xff).unwrap();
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
            BootCapturePif::new(pak_profile, 0xff),
            Err(BootPifError::MissingStorage(SaveType::ControllerPak))
        ));
        for save_type in [
            Some(SaveType::SramBanked),
            Some(SaveType::Eeprom4k),
            Some(SaveType::Eeprom16k),
        ] {
            let mut pif =
                BootCapturePif::new(BootDeviceProfile::for_cartridge_save(save_type), 0xff)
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
    }

    #[test]
    fn boot_pif_eeprom_absent_profiles_mark_channel_4_no_response() {
        let now = Cycles::new(0);
        for save_type in [None, Some(SaveType::SramBanked), Some(SaveType::FlashRam)] {
            let mut pif =
                BootCapturePif::new(BootDeviceProfile::for_cartridge_save(save_type), 0x5a)
                    .unwrap();
            let eeprom_packets: [(&[u8], usize, u8); 4] = [
                (&[0, 0, 0, 0, 1, 3, 0x00, 0xaa, 0xbb, 0xcc, 0xfe], 5, 0x83),
                (&[0, 0, 0, 0, 1, 3, 0xff, 0xaa, 0xbb, 0xcc, 0xfe], 5, 0x83),
                (
                    &[0, 0, 0, 0, 2, 8, 0x04, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0xfe],
                    5,
                    0x88,
                ),
                (
                    &[0, 0, 0, 0, 10, 1, 0x05, 0x00, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0xfe],
                    5,
                    0x81,
                ),
            ];
            for (packet, rx_flag_idx, expected_rx) in eeprom_packets {
                let mut frame = [0; 64];
                frame[..packet.len()].copy_from_slice(packet);
                pif.execute(now, &mut frame).unwrap();
                assert_eq!(
                    frame[rx_flag_idx], expected_rx,
                    "absent EEPROM profile {save_type:?} must mark no-response"
                );
                assert!(!pif.contents_read());
            }
        }
    }

    #[test]
    fn boot_pif_eeprom_profiles_back_status_read_write_timing_and_controller_polls() {
        let _guard = ControllerReadOverride::install([true; 4], |_| panic!("live input sampled"));
        let start = Cycles::new(100);
        let write_done = start.checked_add(fn64_runtime::EEPROM_WRITE_CYCLES).unwrap();
        let write_mid = Cycles::new(write_done.get() - 1);

        for (save_type, expected_id, high_block) in [
            (SaveType::Eeprom4k, [0x00u8, 0x80], 0x41u8),
            (SaveType::Eeprom16k, [0x00u8, 0xc0], 0x41u8),
        ] {
            let mut pif =
                BootCapturePif::new(BootDeviceProfile::for_cartridge_save(Some(save_type)), 0x5a)
                    .expect("EEPROM profile must construct cleanly");

            // 1. Controller-only read on ports 0..1 ending before channel 4 succeeds.
            let mut ctrl_frame = [0xff; 64];
            ctrl_frame[..3].copy_from_slice(&[1, 4, 1]);
            ctrl_frame[7..10].copy_from_slice(&[1, 4, 1]);
            ctrl_frame[14] = 0xfe;
            ctrl_frame[63] = 0;
            pif.execute_with_port0(start, &mut ctrl_frame, [0x80, 0x00, 0x01, 0x02])
                .expect("controller-only Joybus poll must succeed under EEPROM profile");
            assert_eq!(ctrl_frame[3..7], [0x80, 0x00, 0x01, 0x02]);
            assert_eq!(ctrl_frame[8], 0x84);
            assert!(!pif.contents_read());

            // 2. Controller-only status on ports 0..3 with channel 4 skipped (`0x00`) succeeds.
            let mut skip_ch4 = [0; 64];
            for port in 0..4usize {
                skip_ch4[port * 6..][..6].copy_from_slice(&[1, 3, 0x00, 0xaa, 0xbb, 0xcc]);
            }
            skip_ch4[24] = 0x00;
            skip_ch4[25] = 0xfe;
            pif.execute(start, &mut skip_ch4).unwrap();
            assert_eq!(skip_ch4[3..6], [0x05, 0x00, 0x00]);
            for port in 1..4 {
                assert_eq!(skip_ch4[port * 6 + 1], 0x83);
            }

            // 3. CIC-6105 challenge succeeds without marking contents_read.
            let mut challenge = [0; 64];
            challenge[63] = PIF_CONTROL_CIC6105_CHALLENGE;
            pif.execute(start, &mut challenge).unwrap();
            assert_ne!(challenge[0x30..0x3f], [0; 15]);
            assert!(!pif.contents_read());

            // 4. Channel-4 EEPROM status/info probes (0x00 and 0xFF) return chip ID + idle
            //    without marking contents_read.
            for probe_cmd in [0x00u8, 0xff] {
                let mut probe = [0; 64];
                probe[..11].copy_from_slice(&[0, 0, 0, 0, 1, 3, probe_cmd, 0, 0, 0, 0xfe]);
                pif.execute(start, &mut probe).unwrap();
                assert_eq!(probe[5], 3);
                assert_eq!(probe[7..10], [expected_id[0], expected_id[1], 0x00]);
                assert!(
                    !pif.contents_read(),
                    "status probe {probe_cmd:#04x} must not mark contents_read"
                );
            }

            // 5. Channel-4 write (0x05) latches a block, sets busy status (0x80) until
            //    EEPROM_WRITE_CYCLES elapse, rejects concurrent write/read while busy
            //    (without marking contents_read), and commits on deadline.
            let payload = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
            let mut write_frame = [0; 64];
            write_frame[..18].copy_from_slice(&[
                0, 0, 0, 0, 10, 1, 0x05, 0x01, payload[0], payload[1], payload[2], payload[3],
                payload[4], payload[5], payload[6], payload[7], 0xff, 0xfe,
            ]);
            pif.execute(start, &mut write_frame).unwrap();
            assert_eq!(write_frame[16], 0x00, "idle write must accept with 0x00");
            assert!(!pif.contents_read(), "write must not mark contents_read");

            let mut busy_probe = [0; 64];
            busy_probe[..11].copy_from_slice(&[0, 0, 0, 0, 1, 3, 0x00, 0, 0, 0, 0xfe]);
            pif.execute(write_mid, &mut busy_probe).unwrap();
            assert_eq!(busy_probe[7..10], [expected_id[0], expected_id[1], 0x80]);

            let mut busy_write = [0; 64];
            busy_write[..18].copy_from_slice(&[
                0, 0, 0, 0, 10, 1, 0x05, 0x02, 9, 9, 9, 9, 9, 9, 9, 9, 0, 0xfe,
            ]);
            pif.execute(write_mid, &mut busy_write).unwrap();
            assert_eq!(busy_write[16], 0x80, "busy write must return 0x80");

            let mut busy_read = [0; 64];
            busy_read[..17]
                .copy_from_slice(&[0, 0, 0, 0, 2, 8, 0x04, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0xfe]);
            pif.execute(write_mid, &mut busy_read).unwrap();
            assert_eq!(busy_read[5], 0x48, "busy read must flag timeout (0x40)");
            assert!(
                !pif.contents_read(),
                "timed-out busy read must not mark contents_read"
            );

            // 6. After EEPROM_WRITE_CYCLES, status clears busy, reading block 0x01 returns
            //    written bytes and marks contents_read, and block 0x41 distinguishes 4K
            //    wraparound (aliases block 0x01) from 16K distinct storage (returns 0x5a fill).
            let mut ready_probe = [0; 64];
            ready_probe[..11].copy_from_slice(&[0, 0, 0, 0, 1, 3, 0x00, 0, 0, 0, 0xfe]);
            pif.execute(write_done, &mut ready_probe).unwrap();
            assert_eq!(ready_probe[7..10], [expected_id[0], expected_id[1], 0x00]);
            assert!(!pif.contents_read());

            let mut read_written = [0; 64];
            read_written[..17]
                .copy_from_slice(&[0, 0, 0, 0, 2, 8, 0x04, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0xfe]);
            pif.execute(write_done, &mut read_written).unwrap();
            assert_eq!(read_written[5], 8);
            assert_eq!(read_written[8..16], payload);
            assert!(pif.contents_read());

            let mut read_high = [0; 64];
            read_high[..17].copy_from_slice(&[
                0, 0, 0, 0, 2, 8, 0x04, high_block, 0, 0, 0, 0, 0, 0, 0, 0, 0xfe,
            ]);
            pif.execute(write_done, &mut read_high).unwrap();
            let expected_high = match save_type {
                SaveType::Eeprom4k => payload,
                SaveType::Eeprom16k => [0x5a; 8],
                _ => unreachable!(),
            };
            assert_eq!(read_high[8..16], expected_high);
        }
    }

    #[test]
    fn boot_pif_answers_each_read_and_drops_the_frame_for_a_challenge() {
        let mut pif = BootCapturePif::new(
            BootDeviceProfile::for_cartridge_save(Some(SaveType::FlashRam)),
            0xff,
        )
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
        let mut pif = BootCapturePif::new(profile, 0xff).unwrap();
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
