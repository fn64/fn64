use super::*;

mod accessory_swap;
mod boot_capture;
pub use accessory_swap::{AccessorySwap, SwapRefusal, SwapStep};
pub use boot_capture::{BootCapturePif, BootDeviceProfile, BootPifError};

const EEPROM_CHANNEL: usize = 4;
const PIF_JOYBUS_CHANNELS: usize = EEPROM_CHANNEL + 1;
const PIF_TX_FLAG_SKIP: u8 = 0x80;
const PIF_TX_FLAG_RESET: u8 = 0x40;
const PIF_TX_LEN_MASK: u8 = 0x3F;
const EEPROM_BLOCK_BYTES: usize = 8;
/// RX-byte handshake error flags (n64brew PIF-NUS, "RX byte: special flags"):
/// `0x80` means no device on the channel, `0x40` means the device did not send
/// the requested bytes or did not understand the command.
const PIF_CHANNEL_NO_RESPONSE: u8 = 0x80;
const PIF_CHANNEL_TIMEOUT: u8 = 0x40;
const ACCESSORY_BLOCK_BYTES: usize = 32;
const ACCESSORY_ADDR_MASK: u16 = 0xFFE0;
const ACCESSORY_ADDR_RUMBLE_PROBE: u16 = 0x8000;
const ACCESSORY_ADDR_RUMBLE_MOTOR: u16 = 0xC000;

/// Public Joybus accessory addressing sends eleven aligned address bits plus
/// the five-bit polynomial checksum. The public hardware vectors include
/// 0x0020 -> 0x15 and the Rumble motor address 0xC000 -> 0x1B.
fn accessory_address_crc(address: u16) -> u8 {
    let mut block_address = address >> 5;
    let mut crc = 0u8;
    for _ in 0..16 {
        crc <<= 1;
        if block_address & 0x400 != 0 {
            crc = if crc & 0x20 != 0 { crc ^ 0x14 } else { crc | 1 };
        } else if crc & 0x20 != 0 {
            crc ^= 0x15;
        }
        block_address <<= 1;
    }
    crc & 0x1F
}

/// Public Joybus data checksum: CRC-8 seed 0, polynomial 0x85, followed by
/// eight zero augmentation bits. Accessories apply it to 32-byte blocks;
/// public VRU captures apply the same checksum to their shorter payloads.
fn joybus_data_crc(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for byte in data.iter().copied().chain(std::iter::once(0)) {
        for bit in (0..8).rev() {
            let feedback = crc & 0x80 != 0;
            crc <<= 1;
            if byte & (1 << bit) != 0 {
                crc |= 1;
            }
            if feedback {
                crc ^= 0x85;
            }
        }
    }
    crc
}

#[cfg(test)]
fn accessory_data_crc(data: &[u8; ACCESSORY_BLOCK_BYTES]) -> u8 {
    joybus_data_crc(data)
}

fn record_raw_voice_fault(
    observations: &mut PifExecutionObservations,
    command: u8,
    port: usize,
    now: Cycles,
    detail: impl AsRef<str>,
) {
    let context = format!(
        "SI PIF Voice command {command:#04x} on channel {port} is unsupported: {}",
        detail.as_ref()
    );
    fn64_runtime::record_unsupported_event(
        fn64_runtime::UnsupportedSubsystem::Abi,
        format!("abi.si.voice-command-{command:02x}"),
        &context,
        Some(now),
        fn64_runtime::UnsupportedDisposition::LoudTrap,
    );
    if observations.fault.is_none() {
        observations.fault = Some(context);
    }
}

fn record_rejected_pif_command(header: &PifCommandHeader, port: usize, now: Cycles) {
    let PifCommandHeader {
        tx_size,
        rx_size,
        command,
        ..
    } = *header;
    fn64_runtime::record_unsupported_event(
        fn64_runtime::UnsupportedSubsystem::Abi,
        format!("abi.si.pif-command-{command:02x}"),
        format!(
            "SI PIF command {command:#04x} on channel {port} with tx={tx_size} rx={rx_size} is not implemented; reported RX timeout flag {PIF_CHANNEL_TIMEOUT:#04x}"
        ),
        Some(now),
        fn64_runtime::UnsupportedDisposition::ReturnedError,
    );
}

fn accessory_address_parts(pif_ram: &[u8; 64], cursor: usize) -> (u16, u8, u8) {
    let encoded = u16::from_be_bytes([pif_ram[cursor + 3], pif_ram[cursor + 4]]);
    let address = encoded & ACCESSORY_ADDR_MASK;
    let supplied_crc = (encoded & !ACCESSORY_ADDR_MASK) as u8;
    (address, supplied_crc, accessory_address_crc(address))
}

fn voice_zero_address(
    observations: &mut PifExecutionObservations,
    pif_ram: &[u8; 64],
    cursor: usize,
    command: u8,
    port: usize,
    now: Cycles,
) -> Option<u16> {
    let (address, _, _) = accessory_address_parts(pif_ram, cursor);
    if address != 0 {
        record_raw_voice_fault(
            observations,
            command,
            port,
            now,
            format!("address {address:#06x}; public Voice captures establish only address 0x0000"),
        );
        return None;
    }
    Some(address)
}

fn voice_result_payload(result: fn64_runtime::VoiceData) -> [u8; 36] {
    let mut payload = [0u8; 36];
    payload[..4].copy_from_slice(&[0x80, 0x00, 0x0F, 0x00]);
    let scalar_fields = [
        result.warning,
        result.answer_num,
        result.voice_level,
        result.voice_sn,
        result.voice_time,
    ];
    for (index, value) in scalar_fields.into_iter().enumerate() {
        let offset = 4 + index * 2;
        payload[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    for index in 0..5 {
        let offset = 14 + index * 4;
        payload[offset..offset + 2].copy_from_slice(&result.answer[index].to_le_bytes());
        payload[offset + 2..offset + 4].copy_from_slice(&result.distance[index].to_le_bytes());
    }
    payload[34..].copy_from_slice(&[0x40, 0x00]);
    payload
}

fn eeprom_query_response<R: fn64_runtime::RomStorage>(
    pi_dma: &mut fn64_runtime::PiDma<R>,
    now: Cycles,
) -> Option<[u8; 3]> {
    let status = pi_dma.eeprom_status(now)?;
    let identifier = status.kind.joybus_identifier().to_be_bytes();
    Some([identifier[0], identifier[1], u8::from(status.busy) * 0x80])
}

fn mark_no_response(pif_ram: &mut [u8; 64], cursor: usize) {
    pif_ram[cursor + 1] |= PIF_CHANNEL_NO_RESPONSE;
}

fn mark_timeout(pif_ram: &mut [u8; 64], cursor: usize) {
    pif_ram[cursor + 1] |= PIF_CHANNEL_TIMEOUT;
}

/// One committed live standard-controller PIF read walk captured after
/// `commit_authoritative_poll` succeeds.
///
/// Each port slot is `0` when absent from this poll, or `(1 << 32) | word_be`
/// where `word_be` is the four actual Joybus response bytes in big-endian order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommittedControllerPollObservation {
    pub(crate) at: Cycles,
    pub(crate) pads: [u64; 4],
}

#[derive(Default)]
pub(crate) struct PifExecutionObservations {
    pub(crate) save_operations: Vec<fn64_runtime::SaveOperationEvent>,
    pub(crate) controller_operations: Vec<fn64_runtime::ControllerOperationEvent>,
    pub(crate) committed_polls: Vec<CommittedControllerPollObservation>,
    pub(crate) resolved_cartridge_save: Option<CartridgeSaveType>,
    pub(crate) fault: Option<String>,
}

/// Read-only live RDRAM snapshot metadata passed into PIF execution so an
/// unresolved (`NoBootBankSaveDriver`) inferred boot can inspect decompressed
/// guest code on its first Joybus channel-4 EEPROM command.
#[derive(Clone, Copy, Default)]
pub(crate) struct DeferredEepromProbeContext {
    pub(crate) rdram: Option<(*const u8, usize)>,
    pub(crate) pi_dma_epoch: u64,
}

impl PifExecutionObservations {
    fn record_controller(
        &mut self,
        now: Cycles,
        port: usize,
        device: fn64_runtime::ControllerOperationDevice,
        operation: fn64_runtime::ControllerOperationKind,
    ) {
        self.controller_operations
            .push(fn64_runtime::ControllerOperationEvent {
                at: now,
                port: u8::try_from(port).expect("PIF controller port exceeds u8"),
                device,
                operation,
            });
    }
}

/// One step of the Joybus command-block walk. The final byte of PIF RAM
/// holds the control bits (n64brew PIF-NUS). Execution, authoritative-poll
/// preflight, and `fn64-runtime`'s Joybus wire-timing parser share this
/// channel grammar.
enum PifWalkStep {
    /// Skipped channel (`0x00`, `0x80`, `0xC0`, or a non-zero TX with bit
    /// `0x80` set, which takes precedence over `0x40` reset) advancing to
    /// `next` without executing a Joybus handshake.
    SkipChannel { next: usize },
    /// Reset channel (`0xFD`, `0x40`, or a non-zero TX with bit `0x40` set and
    /// `0x80` clear) advancing to `next` without executing a Joybus data
    /// command.
    ResetChannel { next: usize },
    /// `0xFF` dummy byte (does not consume a channel slot).
    Dummy,
    /// `0xFE` format end in either length slot.
    End,
    Command(PifCommandHeader),
}

struct PifCommandHeader {
    tx_size: u8,
    rx_size: u8,
    command: u8,
    rx_off: usize,
    next: usize,
}

impl PifCommandHeader {
    fn has_modeled_shape(&self, port: usize, port_state: fn64_runtime::PortState) -> bool {
        modeled_pif_shape(self.command, port, port_state) == Some((self.tx_size, self.rx_size))
    }
}

/// A handshake that does not fit the command block. The PIF aborts parsing
/// there and ignores it without writing an error flag (n64brew PIF-NUS,
/// "Joybus frame"; ISC `ares` `PIF::joyParse`).
enum PifWalkError {
    TruncatedHeader,
    Overrun { tx_size: u8, rx_size: u8 },
}

impl PifWalkError {
    fn raise_fault(self, pif_ram: &[u8; 64], cursor: usize) -> ! {
        let message = match self {
            Self::TruncatedHeader => {
                format!(
                    "SI PIF command header at {cursor:#x} exceeds the 63-byte Joybus command block"
                )
            }
            Self::Overrun { tx_size, rx_size } => {
                let raw_tx = pif_ram[cursor];
                format!("SI PIF command at {cursor:#x} overruns the 63-byte Joybus command block: raw_tx={raw_tx:#04x} tx={tx_size} rx={rx_size} pif_ram={pif_ram:02x?}")
            }
        };
        crate::guest_crash::raise_guest_fault("si_pif_parse", message)
    }
}

fn decode_pif_step(pif_ram: &[u8; 64], cursor: usize) -> Result<PifWalkStep, PifWalkError> {
    let command_block = &pif_ram[..PIF_CONTROLLER_CONTROL];
    let raw_tx = command_block[cursor];
    match raw_tx {
        0xFF => return Ok(PifWalkStep::Dummy),
        0xFE => return Ok(PifWalkStep::End),
        0xFD => return Ok(PifWalkStep::ResetChannel { next: cursor + 1 }),
        _ => {}
    }
    let skip = raw_tx & PIF_TX_FLAG_SKIP != 0;
    let reset = raw_tx & PIF_TX_FLAG_RESET != 0;
    let tx_size = raw_tx & PIF_TX_LEN_MASK;
    if tx_size == 0 {
        return Ok(if !skip && reset {
            PifWalkStep::ResetChannel { next: cursor + 1 }
        } else {
            PifWalkStep::SkipChannel { next: cursor + 1 }
        });
    }
    let raw_rx = *command_block
        .get(cursor + 1)
        .ok_or(PifWalkError::TruncatedHeader)?;
    if raw_rx == 0xFE {
        return Ok(PifWalkStep::End);
    }
    let command = *command_block
        .get(cursor + 2)
        .ok_or(PifWalkError::TruncatedHeader)?;
    let rx_size = raw_rx & PIF_TX_LEN_MASK;
    let rx_off = cursor + 2 + tx_size as usize;
    let next = rx_off + rx_size as usize;
    if next > PIF_CONTROLLER_CONTROL {
        return Err(PifWalkError::Overrun { tx_size, rx_size });
    }
    if skip {
        return Ok(PifWalkStep::SkipChannel { next });
    }
    if reset {
        return Ok(PifWalkStep::ResetChannel { next });
    }
    Ok(PifWalkStep::Command(PifCommandHeader {
        tx_size,
        rx_size,
        command,
        rx_off,
        next,
    }))
}

fn is_standard_controller(state: fn64_runtime::PortState) -> bool {
    matches!(
        state,
        fn64_runtime::PortState::StandardControllerNoPak
            | fn64_runtime::PortState::StandardControllerControllerPak
            | fn64_runtime::PortState::StandardControllerRumblePak
            | fn64_runtime::PortState::StandardControllerTransferPak
    )
}

/// `(tx, rx)` lengths of each packet the channel's device models, or `None`
/// for a command it does not.
fn modeled_pif_shape(
    command: u8,
    port: usize,
    port_state: fn64_runtime::PortState,
) -> Option<(u8, u8)> {
    let controller_port = port < EEPROM_CHANNEL;
    let is_vru =
        controller_port && matches!(port_state, fn64_runtime::PortState::VoiceRecognitionUnit);
    match command {
        0x00 | 0xFF => Some((1, 3)),
        0x01 if controller_port => Some((1, 4)),
        0x02 if controller_port => Some((3, 33)),
        0x03 if controller_port => Some((35, 1)),
        0x04 if port == EEPROM_CHANNEL => Some((2, 8)),
        0x05 if port == EEPROM_CHANNEL => Some((10, 1)),
        0x09 if is_vru => Some((3, 37)),
        0x0B if is_vru => Some((3, 3)),
        0x0C if is_vru => Some((7, 1)),
        0x0D if is_vru => Some((3, 1)),
        _ => None,
    }
}

/// Voice packets a real VRU answers but whose reply fn64 cannot establish. A
/// PIF error flag would misreport them as unknown to the device, so they trap.
fn is_unestablished_voice_packet(
    pif_ram: &[u8; 64],
    cursor: usize,
    port: usize,
    header: &PifCommandHeader,
    port_state: fn64_runtime::PortState,
) -> bool {
    if port >= EEPROM_CHANNEL
        || !matches!(port_state, fn64_runtime::PortState::VoiceRecognitionUnit)
    {
        return false;
    }
    match header.command {
        0x0A => true,
        0x02 | 0x03 => {
            header.has_modeled_shape(port, port_state) && {
                let (_, supplied, expected) = accessory_address_parts(pif_ram, cursor);
                supplied == expected
            }
        }
        0x0B => {
            header.has_modeled_shape(port, port_state) && pif_ram[cursor + 3..cursor + 5] != [0, 0]
        }
        _ => false,
    }
}

/// PIF control byte `0x02` invokes the CIC-NUS-6105 challenge-response
/// protocol over `pif_ram[0x30..0x3f]` (public N64brew PIF-NUS Command `0x02`
/// specification; nibble state machine from ISC `ares/n64/pif`).
const PIF_CONTROL_CIC6105_CHALLENGE: u8 = 0x02;

/// Compute the 15-byte (30-nibble) CIC-NUS-6105 challenge response from the
/// 15-byte challenge placed at `pif_ram[0x30..0x3f]`.
///
/// Provenance: public N64brew PIF-NUS Command `0x02` documentation and ISC
/// `ares` CIC-NUS-6105 `lut0`/`lut1` nibble state machine.
fn cic_nus_6105_challenge_response(challenge: &[u8; 15]) -> [u8; 15] {
    const LUT0: [u8; 16] = [
        0x4, 0x7, 0xA, 0x7, 0xE, 0x5, 0xE, 0x1, 0xC, 0xF, 0x8, 0xF, 0x6, 0x3, 0x6, 0x9,
    ];
    const LUT1: [u8; 16] = [
        0x4, 0x1, 0xA, 0x7, 0xE, 0x5, 0xE, 0x1, 0xC, 0x9, 0x8, 0x5, 0x6, 0x3, 0xC, 0x9,
    ];

    let mut key: u8 = 0xB;
    let mut use_lut1 = false;
    let mut response = [0u8; 15];
    for (dst, &byte) in response.iter_mut().zip(challenge.iter()) {
        let mut out_byte = 0u8;
        for shift in [4u8, 0u8] {
            let chl = (byte >> shift) & 0xF;
            let rsp = key.wrapping_add(5u8.wrapping_mul(chl)) & 0xF;
            let lut = if use_lut1 { &LUT1 } else { &LUT0 };
            key = lut[usize::from(rsp)];
            let sgn = (rsp >> 3) & 0x1;
            let mag = (if sgn == 1 { !rsp } else { rsp }) & 0x7;
            let mut next_lut1 = if mag % 3 == 1 { sgn == 1 } else { sgn == 0 };
            if use_lut1 && (rsp == 0x1 || rsp == 0x9) {
                next_lut1 = true;
            }
            if use_lut1 && (rsp == 0xB || rsp == 0xE) {
                next_lut1 = false;
            }
            use_lut1 = next_lut1;
            out_byte |= rsp << shift;
        }
        *dst = out_byte;
    }
    response
}

/// Physical ports whose standard-controller read command (`0x01`) the PIF
/// block will answer with live input. Mirrors [`execute_pif_commands`] over
/// the same decoder, so a rejected channel is not a read and does not hide a
/// later one. A frame that execution will trap on returns an empty set, so it
/// neither consults nor stalls on the authoritative input source.
fn standard_controller_read_ports(
    pif_ram: &[u8; 64],
    port_state: impl Fn(usize) -> fn64_runtime::PortState,
) -> fn64_runtime::ControllerPortSet {
    preflight_frame(pif_ram, port_state, PifInput::Live)
        .unwrap_or_else(|_| fn64_runtime::ControllerPortSet::empty())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PifInput {
    Live,
    BootCapture { port0: [u8; 4] },
}

impl PifInput {
    const fn is_live(self) -> bool {
        matches!(self, Self::Live)
    }

    const fn is_boot_capture(self) -> bool {
        matches!(self, Self::BootCapture { .. })
    }
}

fn preflight_frame(
    pif_ram: &[u8; 64],
    port_state: impl Fn(usize) -> fn64_runtime::PortState,
    input: PifInput,
) -> Result<fn64_runtime::ControllerPortSet, BootPifError> {
    if pif_ram[PIF_CONTROLLER_CONTROL] & PIF_CONTROL_CIC6105_CHALLENGE != 0 {
        return Ok(fn64_runtime::ControllerPortSet::empty());
    }
    let mut reads = fn64_runtime::ControllerPortSet::empty();
    let mut port = 0usize;
    let mut cursor = 0usize;
    while cursor < PIF_CONTROLLER_CONTROL && port < PIF_JOYBUS_CHANNELS {
        let header = match decode_pif_step(pif_ram, cursor) {
            Ok(PifWalkStep::SkipChannel { next } | PifWalkStep::ResetChannel { next }) => {
                port += 1;
                cursor = next;
                continue;
            }
            Ok(PifWalkStep::Dummy) => {
                cursor += 1;
                continue;
            }
            Ok(PifWalkStep::End) => break,
            Ok(PifWalkStep::Command(header)) => header,
            Err(_) if input.is_live() => break,
            Err(_) => return Err(BootPifError::MalformedFrame { cursor }),
        };
        let state = if port < EEPROM_CHANNEL {
            port_state(port)
        } else {
            fn64_runtime::PortState::Absent
        };
        if is_unestablished_voice_packet(pif_ram, cursor, port, &header, state) {
            return Err(BootPifError::MalformedFrame { cursor });
        }
        if !header.has_modeled_shape(port, state) {
            // Live preflight only decides whether to poll. The live command
            // executor records the rejection at the actual execution deadline.
            if input.is_live() {
                cursor = header.next;
                port += 1;
                continue;
            }
            let error = BootPifError::UnsupportedCommand {
                port,
                command: header.command,
                tx: header.tx_size,
                rx: header.rx_size,
            };
            fn64_runtime::record_unsupported_event(
                fn64_runtime::UnsupportedSubsystem::Abi,
                "abi.si.capture-pif-command",
                error.to_string(),
                None,
                fn64_runtime::UnsupportedDisposition::ReturnedError,
            );
            return Err(error);
        }
        if input.is_boot_capture() && matches!(header.command, 0x02 | 0x03) {
            let (_, supplied, expected) = accessory_address_parts(pif_ram, cursor);
            if supplied != expected {
                return Err(BootPifError::AccessoryCrc { port });
            }
        }
        if header.command == 0x01 && port < EEPROM_CHANNEL && is_standard_controller(state) {
            reads.insert(
                fn64_runtime::ControllerPort::try_from(port)
                    .expect("standard controller must occupy a physical port"),
            );
        }
        cursor = header.next;
        port += 1;
    }
    Ok(reads)
}

/// The port as accessory reads and writes find it: a swapped-in accessory the
/// game has not identified yet answers like an empty slot.
fn responding_accessory(pif: &fn64_runtime::PifModel, port: usize) -> fn64_runtime::PortState {
    if pif.accessory_responds(port) {
        pif.port_state(port)
    } else {
        fn64_runtime::PortState::StandardControllerNoPak
    }
}

fn execute_pif_commands<R: fn64_runtime::RomStorage>(
    now: Cycles,
    pif_ram: &mut [u8; 64],
    executor: &mut fn64_runtime::Executor,
    pi_dma: &mut fn64_runtime::PiDma<R>,
    observations: &mut PifExecutionObservations,
    input: PifInput,
    deferred_probe: DeferredEepromProbeContext,
) {
    executor.advance_transfer_paks_to(now);
    if pif_ram[PIF_CONTROLLER_CONTROL] & PIF_CONTROL_CIC6105_CHALLENGE != 0 {
        // The challenge owns the response bytes even when CONFIGURE is set.
        let challenge: [u8; 15] = pif_ram[0x30..0x3f]
            .try_into()
            .expect("15-byte CIC-6105 challenge slice");
        let response = cic_nus_6105_challenge_response(&challenge);
        pif_ram[0x2e] = 0;
        pif_ram[0x2f] = 0;
        pif_ram[0x30..0x3f].copy_from_slice(&response);
        pif_ram[PIF_CONTROLLER_CONTROL] = 0;
        return;
    }
    let mut executed_reads = fn64_runtime::ControllerPortSet::empty();
    let collect_extension_polls =
        !input.is_boot_capture() && crate::extension::has_installed_extension();
    let mut poll_pads = [0u64; 4];
    let mut port = 0usize;
    let mut cursor = 0usize;
    while cursor < PIF_CONTROLLER_CONTROL && port < PIF_JOYBUS_CHANNELS {
        let header = match decode_pif_step(pif_ram, cursor) {
            Ok(PifWalkStep::SkipChannel { next } | PifWalkStep::ResetChannel { next }) => {
                port += 1;
                cursor = next;
                continue;
            }
            Ok(PifWalkStep::Dummy) => {
                cursor += 1;
                continue;
            }
            Ok(PifWalkStep::End) | Err(_) => break,
            Ok(PifWalkStep::Command(header)) => header,
        };
        let PifCommandHeader {
            rx_size,
            command,
            rx_off,
            next,
            ..
        } = header;
        pif_ram[cursor + 1] = rx_size;
        let state = if port < EEPROM_CHANNEL {
            executor.pif().port_state(port)
        } else {
            fn64_runtime::PortState::Absent
        };
        if !header.has_modeled_shape(port, state)
            && !is_unestablished_voice_packet(pif_ram, cursor, port, &header, state)
        {
            let device_present = if port < EEPROM_CHANNEL {
                state != fn64_runtime::PortState::Absent
            } else {
                pi_dma.eeprom_status(now).is_some()
            };
            if device_present {
                record_rejected_pif_command(&header, port, now);
                mark_timeout(pif_ram, cursor);
            } else {
                mark_no_response(pif_ram, cursor);
            }
            cursor = next;
            port += 1;
            continue;
        }
        if state == fn64_runtime::PortState::VoiceRecognitionUnit
            && matches!(command, 0x02 | 0x03 | 0x09 | 0x0c | 0x0d)
        {
            let (_, supplied, expected) = accessory_address_parts(pif_ram, cursor);
            if supplied != expected {
                mark_timeout(pif_ram, cursor);
                cursor = next;
                port += 1;
                continue;
            }
        }
        if !input.is_boot_capture()
            && port == EEPROM_CHANNEL
            && matches!(command, 0x00 | 0xFF | 0x04 | 0x05)
            && pi_dma.eeprom_status(now).is_none()
        {
            try_resolve_deferred_eeprom(now, deferred_probe, pi_dma, observations);
        }
        match command {
            0x00 | 0xFF if port < EEPROM_CHANNEL => {
                if state == fn64_runtime::PortState::Absent {
                    mark_no_response(pif_ram, cursor);
                } else {
                    let mut response = executor.identify_controller(port);
                    if state == fn64_runtime::PortState::VoiceRecognitionUnit {
                        response[2] = u8::from(
                            executor
                                .voice_unit(port)
                                .expect("VRU identity exists without VoiceUnit state")
                                .initialized(),
                        );
                    }
                    pif_ram[rx_off..next].copy_from_slice(&response);
                }
            }
            0x00 | 0xFF if port == EEPROM_CHANNEL => {
                if let Some(response) = eeprom_query_response(pi_dma, now) {
                    pif_ram[rx_off..next].copy_from_slice(&response);
                } else {
                    mark_no_response(pif_ram, cursor);
                }
            }
            0x01 if port < EEPROM_CHANNEL => {
                match executor.pif().port_state(port) {
                    state if is_standard_controller(state) => {
                        let physical = fn64_runtime::ControllerPort::try_from(port)
                            .expect("standard controller must occupy a physical port");
                        executed_reads.insert(physical);
                        let response = match input {
                            PifInput::BootCapture { port0 } => {
                                if port == 0 {
                                    port0
                                } else {
                                    executor.pif().read_data_response(port)
                                }
                            }
                            PifInput::Live => match authoritative_input(physical) {
                                Some(input) => input.read_data_response(),
                                None => CONTROLLER_READ_SOURCE.with_borrow_mut(|source| match source {
                                    Some(read) => read(physical).read_data_response(),
                                    None => executor.pif().read_data_response(port),
                                }),
                            },
                        };
                        pif_ram[rx_off..next].copy_from_slice(&response);
                        if collect_extension_polls {
                            poll_pads[port] =
                                (1u64 << 32) | u64::from(u32::from_be_bytes(response));
                        }
                        observations.record_controller(
                            now,
                            port,
                            fn64_runtime::ControllerOperationDevice::StandardController,
                            fn64_runtime::ControllerOperationKind::Read,
                        );
                    }
                    fn64_runtime::PortState::VoiceRecognitionUnit
                    | fn64_runtime::PortState::Absent => mark_no_response(pif_ram, cursor),
                    _ => unreachable!("standard controller states are handled above"),
                }
            }
            0x02 if port < EEPROM_CHANNEL => {
                let (address, supplied, expected) = accessory_address_parts(pif_ram, cursor);
                if supplied != expected && is_standard_controller(executor.pif().port_state(port)) {
                    pif_ram[rx_off..next - 1].fill(0);
                    pif_ram[next - 1] = 0xff;
                    cursor = next;
                    port += 1;
                    continue;
                }
                let mut data = [0u8; ACCESSORY_BLOCK_BYTES];
                match responding_accessory(executor.pif(), port) {
                    fn64_runtime::PortState::StandardControllerRumblePak => {
                        if address >= ACCESSORY_ADDR_RUMBLE_MOTOR {
                            data.fill(u8::from(executor.pif().rumble_active(port)));
                        } else if address >= ACCESSORY_ADDR_RUMBLE_PROBE && executor.pif().rumble_unlocked(port) {
                            data.fill(0x80);
                        }
                    }
                    fn64_runtime::PortState::StandardControllerNoPak => {
                        pif_ram[rx_off..rx_off + ACCESSORY_BLOCK_BYTES].copy_from_slice(&data);
                        pif_ram[next - 1] = joybus_data_crc(&data) ^ 0xFF;
                        cursor = next;
                        port += 1;
                        continue;
                    }
                    fn64_runtime::PortState::Absent => {
                        mark_no_response(pif_ram, cursor);
                        cursor = next;
                        port += 1;
                        continue;
                    }
                    fn64_runtime::PortState::StandardControllerControllerPak => {
                        let pak = executor
                            .controller_pak(port)
                            .expect("typed Controller Pak identity has no storage");
                        let physical_offset = usize::from(pak.active_bank())
                            * fn64_runtime::pfs::PFS_BANK_CAPACITY
                            + usize::from(address);
                        if pak.raw_read_block(address as usize, &mut data).is_err() {
                            pif_ram[rx_off..rx_off + ACCESSORY_BLOCK_BYTES].fill(0);
                            pif_ram[next - 1] = !joybus_data_crc(&[0u8; ACCESSORY_BLOCK_BYTES]);
                            cursor = next;
                            port += 1;
                            continue;
                        }
                        if usize::from(address) < fn64_runtime::pfs::PFS_BANK_CAPACITY {
                            observations
                                .save_operations
                                .push(fn64_runtime::SaveOperationEvent {
                                at: now,
                                device: fn64_runtime::SaveType::ControllerPak,
                                operation: fn64_runtime::SaveOperationKind::Read,
                                offset: u32::try_from(physical_offset)
                                    .expect("Controller Pak physical offset exceeds u32"),
                                len: fn64_runtime::pfs::PFS_BLOCK_SIZE as u32,
                                });
                        }
                    }
                    fn64_runtime::PortState::StandardControllerTransferPak => {
                        executor
                            .transfer_pak_mut(port)
                            .expect("typed Transfer Pak identity has no storage")
                            .read_block(address, &mut data);
                        observations.record_controller(
                            now,
                            port,
                            fn64_runtime::ControllerOperationDevice::TransferPak,
                            fn64_runtime::ControllerOperationKind::Read,
                        );
                    }
                    fn64_runtime::PortState::VoiceRecognitionUnit => {
                        record_raw_voice_fault(
                            observations,
                            command,
                            port,
                            now,
                            "the standard accessory-read packet has no established Voice semantics",
                        );
                        return;
                    }
                }
                pif_ram[rx_off..rx_off + ACCESSORY_BLOCK_BYTES].copy_from_slice(&data);
                pif_ram[next - 1] = joybus_data_crc(&data);
            }
            0x03 if port < EEPROM_CHANNEL => {
                let (address, supplied, expected) = accessory_address_parts(pif_ram, cursor);
                let data: [u8; ACCESSORY_BLOCK_BYTES] = pif_ram
                    [cursor + 5..cursor + 5 + ACCESSORY_BLOCK_BYTES]
                    .try_into()
                    .expect("fixed accessory write payload must be 32 bytes");
                let data_crc = joybus_data_crc(&data);
                if supplied != expected && is_standard_controller(state) {
                    pif_ram[rx_off] = !data_crc;
                    cursor = next;
                    port += 1;
                    continue;
                }
                match responding_accessory(executor.pif(), port) {
                    fn64_runtime::PortState::StandardControllerRumblePak => {
                        if (ACCESSORY_ADDR_RUMBLE_PROBE..ACCESSORY_ADDR_RUMBLE_MOTOR).contains(&address) {
                            executor.set_rumble_unlocked(port, data[ACCESSORY_BLOCK_BYTES - 1] == 0x80);
                        } else if address >= ACCESSORY_ADDR_RUMBLE_MOTOR {
                            executor
                                .set_rumble(port, data[ACCESSORY_BLOCK_BYTES - 1] & 1 != 0)
                                .expect("typed Rumble Pak identity changed during one PIF command");
                            observations.record_controller(
                                now,
                                port,
                                fn64_runtime::ControllerOperationDevice::RumblePak,
                                fn64_runtime::ControllerOperationKind::Control,
                            );
                        }
                        pif_ram[rx_off] = data_crc;
                    }
                    fn64_runtime::PortState::StandardControllerNoPak => {
                        pif_ram[rx_off] = data_crc ^ 0xFF;
                    }
                    fn64_runtime::PortState::Absent => mark_no_response(pif_ram, cursor),
                    fn64_runtime::PortState::StandardControllerControllerPak => {
                        let pak = executor
                            .controller_pak_mut(port)
                            .expect("typed Controller Pak identity has no storage");
                        let physical_offset = usize::from(pak.active_bank())
                            * fn64_runtime::pfs::PFS_BANK_CAPACITY
                            + usize::from(address);
                        if pak.raw_write_block(address as usize, &data).is_err() {
                            pif_ram[rx_off] = !data_crc;
                            cursor = next;
                            port += 1;
                            continue;
                        }
                        if usize::from(address) < fn64_runtime::pfs::PFS_BANK_CAPACITY {
                            observations
                                .save_operations
                                .push(fn64_runtime::SaveOperationEvent {
                                at: now,
                                device: fn64_runtime::SaveType::ControllerPak,
                                operation: fn64_runtime::SaveOperationKind::Write,
                                offset: u32::try_from(physical_offset)
                                    .expect("Controller Pak physical offset exceeds u32"),
                                len: fn64_runtime::pfs::PFS_BLOCK_SIZE as u32,
                                });
                        }
                        pif_ram[rx_off] = data_crc;
                    }
                    fn64_runtime::PortState::StandardControllerTransferPak => {
                        executor
                            .transfer_pak_mut(port)
                            .expect("typed Transfer Pak identity has no storage")
                            .write_block(address, &data);
                        observations.record_controller(
                            now,
                            port,
                            fn64_runtime::ControllerOperationDevice::TransferPak,
                            fn64_runtime::ControllerOperationKind::Write,
                        );
                        pif_ram[rx_off] = data_crc;
                    }
                    fn64_runtime::PortState::VoiceRecognitionUnit => {
                        record_raw_voice_fault(
                            observations,
                            command,
                            port,
                            now,
                            "the standard accessory-write packet has no established Voice semantics",
                        );
                        return;
                    }
                }
            }
            0x04 if port == EEPROM_CHANNEL => {
                let block = pif_ram[cursor + 3];
                match pi_dma.eeprom_read_block(now, block) {
                    Ok(data) => pif_ram[rx_off..next].copy_from_slice(&data),
                    Err(fn64_runtime::EepromError::NoDevice) => mark_no_response(pif_ram, cursor),
                    Err(fn64_runtime::EepromError::Busy { .. }) => mark_timeout(pif_ram, cursor),
                }
            }
            0x05 if port == EEPROM_CHANNEL => {
                let block = pif_ram[cursor + 3];
                let data: [u8; EEPROM_BLOCK_BYTES] = pif_ram
                    [cursor + 4..cursor + 4 + EEPROM_BLOCK_BYTES]
                    .try_into()
                    .expect("fixed EEPROM write payload must be eight bytes");
                match pi_dma.start_eeprom_write(now, block, data) {
                    Ok(_) => pif_ram[rx_off] = 0,
                    Err(fn64_runtime::EepromError::Busy { .. }) => pif_ram[rx_off] = 0x80,
                    Err(fn64_runtime::EepromError::NoDevice) => mark_no_response(pif_ram, cursor),
                }
            }
            0x0B
                if port < EEPROM_CHANNEL
                    && matches!(
                        executor.pif().port_state(port),
                        fn64_runtime::PortState::VoiceRecognitionUnit
                    ) =>
            {
                let arguments = [pif_ram[cursor + 3], pif_ram[cursor + 4]];
                if arguments != [0, 0] {
                    record_raw_voice_fault(
                        observations,
                        command,
                        port,
                        now,
                        format!(
                            "status-query arguments {:02x} {:02x}; public captures establish only 00 00",
                            arguments[0], arguments[1]
                        ),
                    );
                    return;
                }
                let status = executor
                    .voice_unit(port)
                    .expect("VRU identity exists without VoiceUnit state")
                    .wire_status();
                let response = [status, 0];
                pif_ram[rx_off..rx_off + response.len()].copy_from_slice(&response);
                pif_ram[rx_off + response.len()] = joybus_data_crc(&response);
            }
            0x09
                if port < EEPROM_CHANNEL
                    && matches!(
                        executor.pif().port_state(port),
                        fn64_runtime::PortState::VoiceRecognitionUnit
                    ) =>
            {
                if voice_zero_address(observations, pif_ram, cursor, command, port, now).is_none() {
                    return;
                }
                let result = match executor
                    .voice_unit_mut(port)
                    .expect("VRU identity exists without VoiceUnit state")
                    .take_result()
                {
                    Ok(result) => result,
                    Err(error) => {
                        record_raw_voice_fault(
                            observations,
                            command,
                            port,
                            now,
                            format!(
                                "result read without a captured host-injected result: {error:?}"
                            ),
                        );
                        return;
                    }
                };
                let payload = voice_result_payload(result);
                pif_ram[rx_off..rx_off + payload.len()].copy_from_slice(&payload);
                pif_ram[rx_off + payload.len()] = joybus_data_crc(&payload);
                observations.record_controller(
                    now,
                    port,
                    fn64_runtime::ControllerOperationDevice::VoiceRecognitionUnit,
                    fn64_runtime::ControllerOperationKind::Read,
                );
            }
            0x0C
                if port < EEPROM_CHANNEL
                    && matches!(
                        executor.pif().port_state(port),
                        fn64_runtime::PortState::VoiceRecognitionUnit
                    ) =>
            {
                if voice_zero_address(observations, pif_ram, cursor, command, port, now).is_none() {
                    return;
                }
                let data: [u8; 4] = pif_ram[cursor + 5..cursor + 9]
                    .try_into()
                    .expect("fixed Voice control payload must be four bytes");
                let voice = executor
                    .voice_unit_mut(port)
                    .expect("VRU identity exists without VoiceUnit state");
                match data {
                    [0x02, 0, words, 0] => {
                        if let Err(error) = voice.clear_dictionary(words) {
                            observations.fault = Some(format!(
                                "SI PIF Voice clear-dictionary command 0x0c on channel {port} failed for {words} words: {error:?}"
                            ));
                            return;
                        }
                    }
                    [0x00, 0, 0x01, 0] => {
                        if let Err(error) = voice.finish_raw_initialize() {
                            observations.fault = Some(format!(
                                "SI PIF Voice raw initialization-finalize command 0x0c on channel {port} failed: {error:?}"
                            ));
                            return;
                        }
                    }
                    [0x00, 0, 0x06, 0] => {
                        if let Err(error) = voice.start() {
                            observations.fault = Some(format!(
                                "SI PIF Voice start command 0x0c on channel {port} failed: {error:?}"
                            ));
                            return;
                        }
                    }
                    [0x05, 0, 0, 0] => voice.stop(),
                    _ => {
                        record_raw_voice_fault(
                            observations,
                            command,
                            port,
                            now,
                            format!(
                                "control payload {:02x} {:02x} {:02x} {:02x}; only captured initialization-finalize 00 00 01 00, clear-dictionary 02 00 nn 00, start 00 00 06 00, and stop 05 00 00 00 forms are modeled",
                                data[0], data[1], data[2], data[3]
                            ),
                        );
                        return;
                    }
                }
                pif_ram[rx_off] = joybus_data_crc(&data);
                observations.record_controller(
                    now,
                    port,
                    fn64_runtime::ControllerOperationDevice::VoiceRecognitionUnit,
                    fn64_runtime::ControllerOperationKind::Control,
                );
            }
            0x0D
                if port < EEPROM_CHANNEL
                    && matches!(
                        executor.pif().port_state(port),
                        fn64_runtime::PortState::VoiceRecognitionUnit
                    ) =>
            {
                let (address, _, _) = accessory_address_parts(pif_ram, cursor);
                if let Err(error) = executor
                    .voice_unit_mut(port)
                    .expect("VRU identity exists without VoiceUnit state")
                    .raw_initialize_step(address)
                {
                    record_raw_voice_fault(
                        observations,
                        command,
                        port,
                        now,
                        format!(
                            "address {address:#06x} is not the next captured raw initialization write: {error:?}; power and gain writes remain unestablished"
                        ),
                    );
                    return;
                }
                pif_ram[rx_off] = 0;
                observations.record_controller(
                    now,
                    port,
                    fn64_runtime::ControllerOperationDevice::VoiceRecognitionUnit,
                    fn64_runtime::ControllerOperationKind::Control,
                );
            }
            0x0A
                if port < EEPROM_CHANNEL
                    && matches!(
                        executor.pif().port_state(port),
                        fn64_runtime::PortState::VoiceRecognitionUnit
                    ) =>
            {
                record_raw_voice_fault(
                    observations,
                    command,
                    port,
                    now,
                    "public captures do not establish the complete packet, sequencing, and error semantics",
                );
                return;
            }
            _ => unreachable!("PIF command {command:#04x} on channel {port} has a modeled shape but no handler"),
        }
        cursor = next;
        port += 1;
    }
    // The fabric already cleared bit 0x01 when the frame was written; clear
    // the whole byte here too, since hand-rolled joybus code (AKI titles)
    // polls it for completion and a stale bit reads as "PIF still busy".
    pif_ram[PIF_CONTROLLER_CONTROL] = 0;
    if input.is_boot_capture() {
        return;
    }
    fn64_runtime::timing_census::note_pif_walk(
        fn64_runtime::EmulatedInstant::new(now.get()),
        u64::from(executed_reads.bits().count_ones()),
    );
    commit_authoritative_poll(executed_reads, now);
    if collect_extension_polls && !executed_reads.is_empty() {
        observations
            .committed_polls
            .push(CommittedControllerPollObservation {
                at: now,
                pads: poll_pads,
            });
    }
}

pub(crate) fn try_execute_controller_pif<R: fn64_runtime::RomStorage>(
    now: Cycles,
    pif_ram: &mut [u8; 64],
    pi_dma: &mut fn64_runtime::PiDma<R>,
    deferred_probe: DeferredEepromProbeContext,
) -> PifExecutionObservations {
    let mut observations = PifExecutionObservations::default();
    with_executor(|executor| {
        execute_pif_commands(
            now,
            pif_ram,
            executor,
            pi_dma,
            &mut observations,
            PifInput::Live,
            deferred_probe,
        )
    });
    observations
}

#[cfg(test)]
pub(crate) fn execute_controller_pif<R: fn64_runtime::RomStorage>(
    now: Cycles,
    pif_ram: &mut [u8; 64],
    pi_dma: &mut fn64_runtime::PiDma<R>,
) -> PifExecutionObservations {
    let observations = try_execute_controller_pif(
        now,
        pif_ram,
        pi_dma,
        DeferredEepromProbeContext::default(),
    );
    if let Some(fault) = observations.fault {
        panic!("{fault}");
    }
    observations
}

/// `__osSiDeviceBusy(void) -> s32` reads `SI_STATUS_REG` and reports whether
/// either public SI busy bit (`DMA_BUSY = 1`, `IO_BUSY = 2`) is set.
///
/// The exact six-instruction NWXE body captured in the materialized boot bank
/// is `lui/ori/lw/andi/jr/sltu`: it reads `0xA4800018`, masks with `3`, and
/// canonicalizes the result to zero or one. The shim uses the same live device
/// fabric as arbitrary-PC MMIO, so a host binding cannot disagree with the
/// guest-AOT implementation about an in-flight SI transfer.
///
/// # Safety
/// `ctx` must point to a live recompiler context. The function does not access
/// `rdram`, matching the no-argument guest ABI.
#[no_mangle]
pub unsafe extern "C" fn __osSiDeviceBusy_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__osSiDeviceBusy_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let status = crate::pi::read_raw_mmio_word(0xffff_ffff_a480_0018)
            .expect("__osSiDeviceBusy_recomp: SI_STATUS_REG is not mapped");
        ctx.r2 = u64::from(status & 3 != 0);
    })
}

/// `__osSiRawStartDma(s32 direction, u8* dramAddr)` -- `a0`=direction
/// (`ctx->r4`; `OS_READ=0` transfers PIF RAM to RDRAM and `OS_WRITE=1`
/// transfers RDRAM to PIF RAM), `a1`=dramAddr
/// (`ctx->r5`, the PIF command-block buffer's rdram address).
///
/// ## What this really does (this wave, replacing the prior loud trap)
///
/// A real call site (`funcs_15.c` asm 0x80036040-0x80036064, the function
/// this milestone's evidence shows builds a controller-probe PIF block)
/// writes a standard libultra PIF-RAM command block into the buffer before
/// calling this. Each channel has TX and RX length bytes, the TX payload
/// including the command, and space for the RX payload. Execution and
/// authoritative input preflight check for `0xFE` in either length slot before
/// masking the lengths or reading the command. This lets a frame end when a
/// padding byte immediately precedes `0xFE`. A TX skip, reset, or dummy byte
/// consumes only itself. Controller query and read responses come from
/// `PifModel`. A command the channel's device does not model, or one with
/// unexpected TX/RX lengths, sets RX flag `0x40` (`0x80` when no device is
/// connected), leaves the receive bytes alone, and the walk continues. A
/// handshake that does not fit in the 63-byte block ends the walk unflagged.
///
/// Each direction is a separate scheduled 64-byte transfer. SI BUSY stays set
/// until the fabric deadline; only then are bytes committed, MI SI raised,
/// and completion posted through `OS_EVENT_SI` (5, per the public libultra
/// manual's event-code table) via the SAME `Executor::inject_event` path
/// every other completion source uses -- matching `docs/DESIGN.md`
/// section 2's "closing the asymmetry" design point. If no
/// `osSetEventMesg(5, ...)` registration exists yet (this call happening
/// before the game registers its SI event), the post is silently absent
/// (mirrors `advance_time`'s VI-retrace handling of the same
/// not-yet-registered case) rather than panicking -- the DMA itself still
/// completes and the response bytes are still written, matching real
/// hardware where the SI interrupt fires regardless of whether software
/// has hooked it yet.
///
/// Raw EEPROM probe/read/write commands on external channel 4 use the same
/// save backing store as the high-level EEPROM shims. Raw Rumble Pak
/// probe/read/write uses the same typed port identity and motor latch as the
/// high-level motor shims, including the public address and data CRCs. A
/// non-EEPROM save device or an empty controller port reports the PIF
/// no-response bit and leaves the receive bytes alone; bad accessory
/// address checksums trap with command/channel context, while a
/// physical 4-Kbit EEPROM ignores its upper two block-address bits. Controller
/// Pak block I/O uses the same physical image as the high-level PFS model;
/// raw FAT and directory writes therefore determine later high-level note
/// discovery, chains, and free space. The layout and checksum rules follow the
/// public Controller Pak hardware map and filesystem geometry documented by
/// n64brew. Transfer Pak power, status/mode, bank, and Game Boy
/// bus windows use typed cartridge ROM/RAM plus common mapper state. MBC3 RTC
/// oscillator, immutable latch, halt, 9-bit day, and sticky carry state advance
/// on the same guest clock through raw and high-level paths. A separate host
/// API imports/exports the exact-ROM-bound RTC sidecar with explicit wall-time
/// samples. Raw Voice result reads, status, captured five-write initialization,
/// and initialization/clear/start/stop controls share the high-level
/// VoiceUnit lifecycle. Standard accessory read/write packets on a Voice
/// channel, region-dependent `0x0A` dictionary staging, `0x0D` power/gain
/// writes, result reads without a host result, and unestablished `0x0C` forms
/// record a command-specific unsupported event before trapping. Every other
/// rejected raw PIF command to a connected device records its command byte and
/// packet shape as a returned error. High-level shims do not silently authorize
/// fabricated raw-protocol success.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn __osSiRawStartDma_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__osSiRawStartDma_recomp", || {
        // SAFETY: the ABI provides the live process allocation and exclusive context.
        let ctx = unsafe { &mut *ctx };
        // SAFETY: the live backing is readable for any admitted 64-byte SI block.
        let block = unsafe { admit_raw_si_block(rdram, ctx, crate::boot_probe_enabled()) };
        let dram_addr = block.start();
        let kind = match ctx.r4 as u32 {
            0 => fn64_runtime::SiDmaKind::PifToDram,
            1 => fn64_runtime::SiDmaKind::DramToPif,
            direction => panic!("__osSiRawStartDma_recomp: invalid direction {direction}"),
        };
        let rdram_len = block.storage_len();
        ctx.r2 = match crate::pi::start_live_si_dma(
            fn64_runtime::SiDmaRequest { kind, dram_addr },
            PendingSiCompletionOwner::ProcessRdram { rdram, rdram_len },
        ) {
            Ok(()) => 0,
            Err(DeviceFault::SiBusy) => u64::MAX,
            Err(error) => panic!("__osSiRawStartDma_recomp: {error}"),
        };
    })
}

unsafe fn admit_raw_si_block(rdram: *const u8, ctx: &RecompContext, probe: bool) -> GuestSource {
    let block = GuestSource::new("__osSiRawStartDma_recomp", ctx.r5, 64);
    if probe {
        use std::sync::atomic::{AtomicU32, Ordering};
        static CALLS: AtomicU32 = AtomicU32::new(0);
        let n = CALLS.fetch_add(1, Ordering::Relaxed);
        if n < 24 || n.is_multiple_of(512) {
            eprintln!(
                "[boot-probe] __osSiRawStartDma #{n} dir={} dram={:#010x}",
                ctx.r4 as u32,
                block.start().to_kseg0()
            );
            let mut bytes = [0; 64];
            // SAFETY: the live, admitted block is borrowed only before DMA starts.
            unsafe { block.read_into(rdram, &mut bytes) };
            eprintln!("[boot-probe]   block: {:02x?}", bytes);
        }
    }
    block
}

type ControllerReadSource = Box<dyn FnMut(fn64_runtime::ControllerPort) -> fn64_runtime::ContInput>;
type DeferredEepromResolver = Box<
    dyn FnMut(&[u32]) -> Option<(CartridgeSaveType, Box<dyn fn64_runtime::SaveStorage>)>,
>;

struct DeferredEepromResolverState {
    resolver: DeferredEepromResolver,
    progress: crate::pi::DeferredSaveProbeProgress,
}

thread_local! {
    static SESSION_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static CONTROLLER_READ_SOURCE: std::cell::RefCell<Option<ControllerReadSource>> =
        const { std::cell::RefCell::new(None) };
    static DEFERRED_EEPROM_RESOLVER: std::cell::RefCell<Option<DeferredEepromResolverState>> =
        const { std::cell::RefCell::new(None) };
}

/// Register a deterministic runtime EEPROM resolver for boots whose static
/// boot bank contained no save driver (`NoBootBankSaveDriver`, e.g. compressed
/// or overlay-loaded engines).
///
/// The callback runs only on a Joybus channel-4 EEPROM command while no EEPROM
/// is mounted, receives big-endian MIPS words from populated live RDRAM
/// starting at physical `0x0000_0000` (`0x8000_0000`), and is disarmed once an
/// `Eeprom4k` or `Eeprom16k` chip is attached or when the session resets.
/// Explicit `None` overrides and Advanced Homebrew headers never install this.
pub fn set_deferred_eeprom_resolver(
    resolver: impl FnMut(&[u32]) -> Option<(CartridgeSaveType, Box<dyn fn64_runtime::SaveStorage>)>
        + 'static,
) {
    DEFERRED_EEPROM_RESOLVER.with_borrow_mut(|slot| {
        *slot = Some(DeferredEepromResolverState {
            resolver: Box::new(resolver),
            progress: crate::pi::DeferredSaveProbeProgress::default(),
        });
    });
}

pub(crate) fn clear_deferred_eeprom_resolver() {
    DEFERRED_EEPROM_RESOLVER.with_borrow_mut(|slot| *slot = None);
}

#[cfg(feature = "recomp-rs")]
pub(crate) fn deferred_eeprom_probe_progress() -> crate::pi::DeferredSaveProbeProgress {
    DEFERRED_EEPROM_RESOLVER
        .with_borrow(|slot| slot.as_ref().map_or_default(|state| state.progress))
}

#[cfg(feature = "recomp-rs")]
pub(crate) fn restore_deferred_eeprom_probe_progress(
    progress: crate::pi::DeferredSaveProbeProgress,
) {
    DEFERRED_EEPROM_RESOLVER.with_borrow_mut(|slot| {
        if let Some(state) = slot.as_mut() {
            state.progress = progress;
        }
    });
}

/// Snapshot big-endian MIPS instruction words from populated live RDRAM
/// starting at physical `0x0000_0000` (`0x8000_0000`), trimmed to the last
/// nonzero 4 KiB page.
///
/// # Safety
/// `rdram_ptr` must be valid for `rdram_len` bytes on the single emulation
/// thread while no guest coroutine is concurrently mutating RDRAM.
pub(crate) unsafe fn read_populated_rdram_words(rdram_ptr: *const u8, rdram_len: usize) -> Vec<u32> {
    const PAGE_WORDS: usize = 1024;
    let word_count = rdram_len.min(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE) / 4;
    let mut words = Vec::with_capacity(word_count);
    let mut last_nonzero_page = 0usize;
    // Native-endian word reads match `PhysicalRdramRead::read_u32`.
    let word_ptr = rdram_ptr as *const u32;
    for page_start in (0..word_count).step_by(PAGE_WORDS) {
        let page_end = (page_start + PAGE_WORDS).min(word_count);
        let mut page_nonzero = false;
        for idx in page_start..page_end {
            let word = unsafe { word_ptr.add(idx).read_unaligned() };
            if word != 0 {
                page_nonzero = true;
            }
            words.push(word);
        }
        if page_nonzero {
            last_nonzero_page = page_end;
        }
    }
    words.truncate(last_nonzero_page);
    words
}

fn try_resolve_deferred_eeprom<R: fn64_runtime::RomStorage>(
    now: Cycles,
    ctx: DeferredEepromProbeContext,
    pi_dma: &mut fn64_runtime::PiDma<R>,
    observations: &mut PifExecutionObservations,
) {
    let Some((rdram_ptr, rdram_len)) = ctx.rdram else {
        return;
    };
    let should_scan = DEFERRED_EEPROM_RESOLVER.with_borrow(|slot| {
        let Some(state) = slot.as_ref() else {
            return false;
        };
        state.progress.should_scan(now, ctx.pi_dma_epoch)
    });
    if !should_scan {
        return;
    }

    // SAFETY: `ctx.rdram` comes from `host.runtime_rdram` inside a live device
    // advance on the single emulation thread; no guest coroutine runs during
    // device execution.
    let words = unsafe { read_populated_rdram_words(rdram_ptr, rdram_len) };

    let resolved = DEFERRED_EEPROM_RESOLVER.with_borrow_mut(|slot| {
        let state = slot.as_mut()?;
        state.progress.record_scan(now, ctx.pi_dma_epoch);
        let outcome = (state.resolver)(&words);
        if outcome.is_some() {
            *slot = None;
        }
        outcome
    });

    if let Some((save_type, storage)) = resolved {
        // host-invariant: deferred Joybus channel-4 resolver only constructs EEPROM storage
        assert!(
            matches!(
                save_type,
                CartridgeSaveType::Eeprom4k | CartridgeSaveType::Eeprom16k
            ),
            "deferred EEPROM resolver returned non-EEPROM save type {save_type:?}"
        );
        // host-invariant: deferred EEPROM storage is created with exact device capacity
        assert_eq!(
            storage.len(),
            save_type.byte_len(),
            "deferred EEPROM storage length does not match {save_type:?}"
        );
        pi_dma.set_save(storage);
        observations.resolved_cartridge_save = Some(save_type);
    }
}

pub(crate) fn reset_for_session() {
    SESSION_EPOCH.with(|epoch| {
        epoch.set(
            epoch
                .get()
                .checked_add(1)
                .expect("SI session epoch overflow"),
        );
    });
    CONTROLLER_READ_SOURCE.with_borrow_mut(|source| *source = None);
    DEFERRED_EEPROM_RESOLVER.with_borrow_mut(|slot| *slot = None);
    AUTHORITATIVE_POLLS.with_borrow_mut(|state| *state = None);
    HELD_TIME_TARGET.set(None);
}

/// Overrides input only at successful standard-controller Joybus reads. Queries,
/// absent ports and accessories keep their hardware semantics. The callback runs
/// inside device execution and must not call back into the ABI.
#[must_use = "dropping this guard restores live input and the original port configuration"]
pub struct ControllerReadOverride {
    attached: [bool; 4],
    session_epoch: u64,
    // Both the device and its input source belong to the installing thread.
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl ControllerReadOverride {
    pub fn install(
        driven: [bool; 4],
        read: impl FnMut(fn64_runtime::ControllerPort) -> fn64_runtime::ContInput + 'static,
    ) -> Self {
        CONTROLLER_READ_SOURCE.with_borrow_mut(|source| {
            assert!(
                source.is_none(),
                "a controller read override is already active"
            );
            assert!(
                !AUTHORITATIVE_POLLS.with_borrow(Option::is_some),
                "an authoritative controller input source is already installed"
            );
            *source = Some(Box::new(read));
        });
        let attached = with_executor(|executor| {
            std::array::from_fn(|port| {
                let attach = driven[port]
                    && executor.pif().port_state(port) == fn64_runtime::PortState::Absent;
                if attach {
                    executor.set_controller_port_state(
                        port,
                        fn64_runtime::PortState::StandardControllerNoPak,
                    );
                }
                attach
            })
        });
        Self {
            attached,
            session_epoch: SESSION_EPOCH.with(std::cell::Cell::get),
            _thread: std::marker::PhantomData,
        }
    }
}

impl Drop for ControllerReadOverride {
    fn drop(&mut self) {
        if SESSION_EPOCH.with(std::cell::Cell::get) != self.session_epoch {
            return;
        }
        CONTROLLER_READ_SOURCE.with_borrow_mut(|source| source.take());
        if !crate::executor_is_active() {
            return;
        }
        with_executor(|executor| {
            for (port, attached) in self.attached.iter().enumerate() {
                if *attached {
                    executor.set_controller_port_state(port, fn64_runtime::PortState::Absent);
                }
            }
        });
    }
}

struct AuthoritativePollState {
    prefix: PollProgress,
    polls: fn64_runtime::AuthoritativeControllerPolls,
    /// Why the last advance stopped, until the same poll succeeds.
    wait: Option<fn64_runtime::ControllerInputWait>,
    /// Set by SI for the current advance and consumed by the central time commit.
    gate_hold: Option<fn64_runtime::ControllerInputWait>,
    /// True after `advance_virtual_time` stepped one HLE render chunk and then
    /// stopped on a controller input wait; consumed on the succeeding retry so
    /// a waiting run steps the exact same HLE chunk count as a ready replay.
    hle_stepped_before_wait: bool,
}

thread_local! {
    static AUTHORITATIVE_POLLS: std::cell::RefCell<Option<AuthoritativePollState>> =
        const { std::cell::RefCell::new(None) };
    /// Latest device-time target the host asked for and has not yet reached
    /// because a poll's input was missing. It survives shorter advances until
    /// simulated time reaches it, and also the source that was late: the guest
    /// has spent that time already.
    static HELD_TIME_TARGET: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuthoritativeInputInstallError {
    #[error("an authoritative controller input source is already installed")]
    AlreadyInstalled,
    #[error("a scripted controller read override is active")]
    ReadOverrideActive,
    #[error(transparent)]
    Config(#[from] fn64_runtime::BrokerConfigError),
}

/// Makes a [`fn64_runtime::ControllerInputSource`] the only authority for
/// standard-controller read input.
///
/// While installed, every SI/PIF transaction that reads a standard controller
/// is one *poll*: it is admitted (one exact [`InputBundle`] is latched for the
/// global [`fn64_runtime::ControllerPollOrdinal`]) on the exact bytes the PIF
/// will execute and before it samples anything, every read port of that
/// transaction answers from the same bundle, and the ordinal advances once when
/// the transaction commits. If the source reports `Missing`, the SI event and
/// everything after it in its cycle do not execute: see
/// [`controller_input_wait`]. Live `set_controller_state` input is never
/// consulted. The source runs inside device-time commit and must not call back
/// into the ABI.
///
/// Dropping the guard restores live input and the original port identities. If
/// an advance is waiting for input then, the next [`run_one_step`] finishes it
/// with live input before any guest runs.
///
/// [`InputBundle`]: fn64_runtime::InputBundle
#[must_use = "dropping this guard restores live input and the original port configuration"]
pub struct AuthoritativeControllerInput {
    attached: [bool; 4],
    session_epoch: u64,
    // The device and its input source belong to the installing thread.
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl AuthoritativeControllerInput {
    /// Session ports that are physically absent are attached as standard
    /// controllers for the guard's lifetime, matching [`ControllerReadOverride`].
    pub fn install(
        source: Box<dyn fn64_runtime::ControllerInputSource>,
        session: fn64_runtime::NetplaySessionId,
        ports: fn64_runtime::ControllerPortSet,
        first: fn64_runtime::ControllerPollOrdinal,
    ) -> Result<Self, AuthoritativeInputInstallError> {
        let polls = fn64_runtime::AuthoritativeControllerPolls::new(source, session, ports, first)?;
        if CONTROLLER_READ_SOURCE.with_borrow(Option::is_some) {
            return Err(AuthoritativeInputInstallError::ReadOverrideActive);
        }
        AUTHORITATIVE_POLLS.with_borrow_mut(|state| {
            if state.is_some() {
                return Err(AuthoritativeInputInstallError::AlreadyInstalled);
            }
            *state = Some(AuthoritativePollState {
                prefix: PollProgress::default(),
                polls,
                wait: None,
                gate_hold: None,
                hle_stepped_before_wait: false,
            });
            Ok(())
        })?;
        let attached = with_executor(|executor| {
            std::array::from_fn(|port| {
                let attach = ports.contains(
                    fn64_runtime::ControllerPort::try_from(port)
                        .expect("array index is a physical port"),
                ) && executor.pif().port_state(port)
                    == fn64_runtime::PortState::Absent;
                if attach {
                    executor.set_controller_port_state(
                        port,
                        fn64_runtime::PortState::StandardControllerNoPak,
                    );
                }
                attach
            })
        });
        Ok(Self {
            attached,
            session_epoch: SESSION_EPOCH.with(std::cell::Cell::get),
            _thread: std::marker::PhantomData,
        })
    }
}

impl Drop for AuthoritativeControllerInput {
    fn drop(&mut self) {
        if SESSION_EPOCH.with(std::cell::Cell::get) != self.session_epoch {
            return;
        }
        AUTHORITATIVE_POLLS.with_borrow_mut(|state| state.take());
        if !crate::executor_is_active() {
            return;
        }
        with_executor(|executor| {
            for (port, attached) in self.attached.iter().enumerate() {
                if *attached {
                    executor.set_controller_port_state(port, fn64_runtime::PortState::Absent);
                }
            }
        });
    }
}

fn with_authoritative_polls<T>(read: impl FnOnce(&AuthoritativePollState) -> T) -> Option<T> {
    AUTHORITATIVE_POLLS.with_borrow(|state| state.as_ref().map(read))
}

/// The typed reason device time is held back, if the installed authoritative
/// source has not yet delivered the input for the next controller poll.
///
/// While this is `Some`, the SI event of that poll has not executed: every
/// event ordered before it at its deadline has committed (the SI event reads
/// the PIF image they may have written), the SI event itself and everything
/// after it in the same cycle are still pending, the poll ordinal did not
/// advance, and no previous or neutral input was substituted.
/// [`run_one_step`] runs no guest and returns `false`, and
/// [`advance_virtual_time`] reports the same wait without stepping anything.
/// The host resolves it by delivering input to the source and calling either
/// again; it must not step the guest or inject live input in the meantime.
pub fn controller_input_wait() -> Option<fn64_runtime::ControllerInputWait> {
    with_authoritative_polls(|state| state.wait).flatten()
}

/// The ordinal the next committed authoritative controller poll will consume.
pub fn authoritative_controller_poll_ordinal() -> Option<fn64_runtime::ControllerPollOrdinal> {
    with_authoritative_polls(|state| state.polls.next_ordinal())
}

/// Evidence for the most recently committed authoritative poll.
pub fn last_committed_controller_poll() -> Option<fn64_runtime::CommittedControllerPoll> {
    with_authoritative_polls(|state| state.progress().last).flatten()
}

/// The terminal protocol error that poisoned the authoritative source, if any.
pub fn authoritative_controller_input_failure() -> Option<fn64_runtime::InputSourceError> {
    with_authoritative_polls(|state| state.polls.failure()).flatten()
}

/// Record that the central time commit toward `target` stopped at a poll
/// whose input is missing. A later, shorter target never shortens `target`.
pub(crate) fn hold_controller_input_wait(wait: fn64_runtime::ControllerInputWait, target: u64) {
    AUTHORITATIVE_POLLS.with_borrow_mut(|state| {
        let state = state
            .as_mut()
            .expect("a controller input wait requires an installed authoritative source");
        state.wait = Some(wait);
    });
    let held = HELD_TIME_TARGET.get();
    HELD_TIME_TARGET.set(Some(held.map_or(target, |held| held.max(target))));
}

/// The held target is discharged only once simulated time has reached it.
pub(crate) fn release_reached_controller_time_target(now: u64) {
    if HELD_TIME_TARGET.get().is_some_and(|target| target <= now) {
        HELD_TIME_TARGET.set(None);
    }
}

pub(crate) fn held_controller_time_target() -> Option<u64> {
    HELD_TIME_TARGET.get()
}

/// Record that `advance_virtual_time` already stepped its HLE render chunk
/// before stopping on a missing poll wait.
pub(crate) fn mark_hle_stepped_before_wait() {
    AUTHORITATIVE_POLLS.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.hle_stepped_before_wait = true;
        }
    });
}

/// Consume whether `advance_virtual_time` already stepped its HLE chunk before
/// the wait that just resolved.
pub(crate) fn take_hle_stepped_before_wait() -> bool {
    AUTHORITATIVE_POLLS.with_borrow_mut(|state| {
        state
            .as_mut()
            .is_some_and(|s| std::mem::take(&mut s.hle_stepped_before_wait))
    })
}

/// True when an authoritative controller input source is currently installed.
pub(crate) fn authoritative_controller_input_installed() -> bool {
    AUTHORITATIVE_POLLS.with_borrow(Option::is_some)
}

/// Consume the hold the SI-turn gate raised during the device advance that
/// just ran.
pub(crate) fn take_controller_gate_hold() -> Option<fn64_runtime::ControllerInputWait> {
    AUTHORITATIVE_POLLS.with_borrow_mut(|state| state.as_mut().and_then(|s| s.gate_hold.take()))
}

/// Whether the SI-turn gate stopped the device advance in progress.
pub(crate) fn controller_gate_hold_pending() -> bool {
    with_authoritative_polls(|state| state.gate_hold.is_some()).unwrap_or(false)
}

/// Admit the poll of one SI command `image`: `Ok` when it reads no standard
/// controller or its bundle is latched, `Err` when its input is missing.
fn admit_pif_image(image: &[u8; 64]) -> Result<(), fn64_runtime::ControllerInputWait> {
    let reads = with_executor(|executor| {
        standard_controller_read_ports(image, |port| executor.pif().port_state(port))
    });
    if reads.is_empty() {
        return Ok(());
    }
    let admission = AUTHORITATIVE_POLLS.with_borrow_mut(|state| {
        state
            .as_mut()
            .expect("authoritative source checked by the caller")
            .polls
            .admit(reads)
    });
    match admission {
        Ok(fn64_runtime::PollAdmission::Latched(_)) => Ok(()),
        Ok(fn64_runtime::PollAdmission::Waiting(wait)) => Err(wait),
        Err(error) => panic!("authoritative controller poll rejected at an SI deadline: {error}"),
    }
}

/// Pure pre-admission at a time-commit boundary, run before anything at
/// `boundary` (renderer settlement, clocks, devices) is touched.
///
/// It only decides when the pending SI event is the very first event of the
/// boundary: then nothing can be ordered before it, and a `Missing` result
/// leaves the whole simulation -- clocks, RDRAM, SI and renderer -- exactly as
/// it was, however often the host retries. When an earlier same-cycle event
/// exists that event must commit first and [`gate_pif_execution`] decides at
/// the SI event's own turn instead.
pub(crate) fn admit_due_controller_poll(
    boundary: u64,
) -> Result<(), fn64_runtime::ControllerInputWait> {
    if !AUTHORITATIVE_POLLS.with_borrow(Option::is_some) {
        return Ok(());
    }
    let Some(pending) = with_host(|host| host.device_fabric.pending_pif_execution()) else {
        return Ok(());
    };
    if pending.deadline.get() != boundary || !pending.first_in_event_order {
        return Ok(());
    }
    admit_pif_image(&pending.image)
}

/// Re-ask the source for the poll a previous advance stopped at. `Some` means
/// its input is still missing and nothing may advance; `None` means there is
/// no held wait or the input has arrived. Reads no state it does not leave
/// untouched.
pub(crate) fn recheck_held_controller_wait() -> Option<fn64_runtime::ControllerInputWait> {
    controller_input_wait()?;
    let pending = with_host(|host| host.device_fabric.pending_pif_execution())?;
    admit_pif_image(&pending.image).err()
}

/// SI-turn gate: called by the device fabric with the exact image an SI event
/// is about to execute, after every earlier event of the same cycle has
/// committed. Returns `false` to leave the SI event unexecuted.
///
/// Exact interleaving closed here: earlier same-cycle events (an SP-to-RDRAM
/// DMA, a renderer copyback, a DPC retirement) commit before the SI event, and
/// the input wait holds exactly at the SI event's turn, never before them. The
/// image itself is PIF RAM, which no event can change while the SI is busy
/// (CPU PIF stores fault with `SiBusy`), so the read set decided here is the
/// one the PIF executes. A previously latched bundle whose read set no longer
/// matches is invalidated by the poll gate and traps.
pub(crate) fn gate_pif_execution(image: &[u8; 64]) -> bool {
    if !AUTHORITATIVE_POLLS.with_borrow(Option::is_some) {
        return true;
    }
    match admit_pif_image(image) {
        Ok(()) => {
            AUTHORITATIVE_POLLS.with_borrow_mut(|state| {
                if let Some(state) = state {
                    state.wait = None;
                }
            });
            true
        }
        Err(wait) => {
            AUTHORITATIVE_POLLS.with_borrow_mut(|state| {
                state
                    .as_mut()
                    .expect("authoritative source checked above")
                    .gate_hold = Some(wait);
            });
            false
        }
    }
}

/// Input latched for `port`'s read, or `None` when no authoritative source is
/// installed. With one installed, a read without an admitted poll traps.
fn authoritative_input(port: fn64_runtime::ControllerPort) -> Option<fn64_runtime::ContInput> {
    let latched = with_authoritative_polls(|state| state.polls.latched_input(port))?;
    match latched {
        Ok(input) => Some(input),
        Err(error) => panic!("SI PIF standard-controller read: {error}"),
    }
}

fn commit_authoritative_poll(executed: fn64_runtime::ControllerPortSet, now: Cycles) {
    let outcome = AUTHORITATIVE_POLLS.with_borrow_mut(|state| {
        let state = state.as_mut()?;
        if executed.is_empty() && !state.polls.is_latched() {
            return None;
        }
        Some(state.polls.commit(executed, now))
    });
    if let Some(Err(error)) = outcome {
        panic!(
            "SI PIF controller poll commit at guest cycle {}: {error}",
            now.get()
        );
    }
}

/// Host-facing input seam: feed controller `port`'s live button/stick state
/// so the game's next `osContGetReadData` reflects it. `buttons` is the N64
/// `OSContPad.button` bitmask (`oot-decomp/include/controller.h:4-17`:
/// `BTN_A = 0x8000`, `BTN_B = 0x4000`, `BTN_Z = 0x2000`, `BTN_START = 0x1000`,
/// d-pad `0x0800..0x0100`, `BTN_L = 0x0020`, `BTN_R = 0x0010`, C-buttons
/// `0x0008..0x0001`); `stick_x`/`stick_y` are the signed analog values
/// (`OSContPad.stick_x`/`stick_y`, centered at 0). A scripted-input harness
/// (`examples/oot-boot`) calls this to drive OoT headlessly. Idle by default,
/// so an un-driven boot sees an honest neutral pad.
pub fn set_controller_state(port: usize, buttons: u16, stick_x: i8, stick_y: i8) {
    let input = fn64_runtime::si::ContInput {
        button: buttons,
        stick_x,
        stick_y,
    };
    with_executor(|exec| exec.set_controller_input(port, input));
}

/// Host-facing accessory seam. The configured identity is the single source
/// used by controller queries, Controller Pak calls, and Rumble Pak calls.
pub fn set_controller_port_state(port: usize, state: fn64_runtime::PortState) {
    with_executor(|exec| exec.set_controller_port_state(port, state));
}

/// Host-facing runtime configuration for a linear bank-switched Controller
/// Pak. This replaces the retained Pak on `port` and selects it as the active
/// accessory; games do not need to be recompiled for a different capacity.
pub fn set_controller_pak_bank_count(
    port: usize,
    bank_count: fn64_runtime::ControllerPakBankCount,
) {
    with_executor(|exec| {
        exec.attach_controller_pak(
            port,
            fn64_runtime::ControllerPak::with_bank_count(bank_count),
        );
    });
}

/// Attach a Game Boy cartridge image and optional persistent RAM image to a
/// configured Transfer Pak. The cartridge header selects the typed mapper;
/// unsupported cartridge types and wrong RAM sizes are returned explicitly.
pub fn insert_transfer_pak_cartridge(
    port: usize,
    rom: Vec<u8>,
    ram: Option<Vec<u8>>,
) -> Result<(), fn64_runtime::TransferPakError> {
    with_executor(|exec| exec.insert_transfer_pak_cartridge(port, rom, ram))
}

/// Attach a Game Boy cartridge while restoring caller-loaded MBC3 battery
/// metadata. The host supplies the wall-clock sample explicitly; neither the
/// ABI nor runtime reads `SystemTime`.
pub fn insert_transfer_pak_cartridge_with_battery(
    port: usize,
    rom: Vec<u8>,
    ram: Option<Vec<u8>>,
    restore: Option<fn64_runtime::Mbc3BatteryRestore>,
) -> Result<(), fn64_runtime::TransferPakError> {
    with_executor(|exec| exec.insert_transfer_pak_cartridge_with_battery(port, rom, ram, restore))
}

/// Export the current cartridge's battery-backed RTC at the executor's exact
/// guest cycle and a caller-supplied host checkpoint.
pub fn checkpoint_transfer_pak_battery(
    port: usize,
    checkpoint: fn64_runtime::HostUnixNanos,
) -> Result<Option<fn64_runtime::Mbc3BatteryMetadata>, fn64_runtime::TransferPakError> {
    with_executor(|exec| exec.checkpoint_transfer_pak_battery(port, checkpoint))
}

/// Read back the physical Rumble Pak output for a host haptics backend.
pub fn rumble_active(port: usize) -> bool {
    with_executor(|exec| exec.pif().rumble_active(port))
}

/// Public Controller Manager maximum: the four physical controller ports.
const MAXCONTROLLERS: usize = 4;
const OS_EVENT_SI: u32 = 5;
const PIF_CONTROLLER_CONTROL: usize = 63;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControllerPollKind {
    Query,
    Read,
}

impl ControllerPollKind {
    const fn request(self) -> fn64_runtime::SiDmaKind {
        match self {
            Self::Query => fn64_runtime::SiDmaKind::ControllerQuery,
            Self::Read => fn64_runtime::SiDmaKind::ControllerRead,
        }
    }

    const fn command(self) -> u8 {
        match self {
            Self::Query => 0xFF,
            Self::Read => 0x01,
        }
    }

    const fn response_len(self) -> usize {
        match self {
            Self::Query => 3,
            Self::Read => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CompletedControllerChannel {
    error: u8,
    response: [u8; 4],
}

/// The status-query frame libultra writes for `osPfsIsPlug`: the same
/// per-channel status request as `osContStartQuery`.
pub(crate) fn controller_query_pif_command(channels: usize) -> [u8; 64] {
    controller_pif_command(ControllerPollKind::Query, channels)
}

fn controller_pif_command(kind: ControllerPollKind, channels: usize) -> [u8; 64] {
    assert!(
        channels <= MAXCONTROLLERS,
        "Controller Manager channel prefix {channels} exceeds MAXCONTROLLERS (4)"
    );
    let mut packet = [0u8; 64];
    let mut cursor = 0usize;
    for _ in 0..channels {
        packet[cursor] = 1;
        packet[cursor + 1] = kind.response_len() as u8;
        packet[cursor + 2] = kind.command();
        cursor += 3 + kind.response_len();
    }
    packet[cursor] = 0xFE;
    // The public PIF command-byte protocol clears this control byte only
    // after command execution. Getters use it to reject a still-live poll.
    packet[PIF_CONTROLLER_CONTROL] = 1;
    packet
}

fn completed_controller_channels(
    packet: &[u8; 64],
    kind: ControllerPollKind,
) -> Vec<CompletedControllerChannel> {
    assert_eq!(
        packet[PIF_CONTROLLER_CONTROL], 0,
        "Controller Manager {:?} result requested before the SI/PIF transaction completed",
        kind
    );
    let mut channels = Vec::new();
    let mut cursor = 0usize;
    loop {
        let PifCommandHeader {
            tx_size: tx,
            rx_size: rx,
            command,
            rx_off,
            next,
        } = match decode_pif_step(packet, cursor)
            .unwrap_or_else(|err| err.raise_fault(packet, cursor))
        {
            PifWalkStep::End => break,
            PifWalkStep::Command(header) => header,
            PifWalkStep::SkipChannel { .. }
            | PifWalkStep::ResetChannel { .. }
            | PifWalkStep::Dummy => {
                panic!(
                    "completed Controller Manager packet has an unexpected escape at {cursor:#x}"
                )
            }
        };
        assert!(
            channels.len() < MAXCONTROLLERS,
            "completed Controller Manager packet exceeds MAXCONTROLLERS (4)"
        );
        assert_eq!(tx, 1, "completed Controller Manager packet has tx={tx}");
        assert_eq!(
            usize::from(rx),
            kind.response_len(),
            "completed Controller Manager {:?} packet has rx={rx}",
            kind
        );
        assert_eq!(
            command,
            kind.command(),
            "completed PIF packet is not the paired Controller Manager {:?} transaction",
            kind
        );
        let mut response = [0u8; 4];
        response[..kind.response_len()].copy_from_slice(&packet[rx_off..next]);
        channels.push(CompletedControllerChannel {
            error: (packet[cursor + 1] & 0xC0) >> 4,
            response,
        });
        cursor = next;
        assert!(
            cursor < PIF_CONTROLLER_CONTROL,
            "completed Controller Manager packet lacks a format terminator"
        );
    }
    channels
}

/// `osPfsIsPlug`'s port bits once its query has run. A swap may have changed a
/// port since `submitted` was latched, so that port's bit comes from its status
/// reply in `packet`. Every other port keeps the submitted bit.
pub(crate) fn pak_bitpattern_after_swaps(submitted: u8, packet: &[u8; 64]) -> u8 {
    let swapped = with_executor(|executor| {
        std::array::from_fn::<bool, 4, _>(|port| {
            executor.pif().accessory_link(port) != fn64_runtime::AccessoryLink::Wired
        })
    });
    if swapped == [false; 4] {
        return submitted;
    }
    completed_controller_channels(packet, ControllerPollKind::Query)
        .iter()
        .enumerate()
        .filter(|(port, _)| swapped[*port])
        .fold(submitted, |pattern, (port, channel)| {
            let present =
                channel.error == 0 && channel.response[2] & fn64_runtime::CONT_CARD_ON != 0;
            pattern & !(1 << port) | (u8::from(present) << port)
        })
}

fn completed_controller_packet(kind: ControllerPollKind) -> Vec<CompletedControllerChannel> {
    let packet = with_host(|host| *host.device_fabric.pif_ram());
    completed_controller_channels(&packet, kind)
}

fn controller_completion_message(mq_addr: RdramAddr, exclusive: bool, shim: &str) -> Mesg {
    with_executor(|exec| {
        let (registered, message) = exec.event_registration(OS_EVENT_SI).unwrap_or_else(|| {
            panic!("{shim}: OS_EVENT_SI has no registered completion message queue")
        });
        assert_eq!(
            registered,
            mq_addr,
            "{shim}: queue {:#010x} is not the OS_EVENT_SI target {:#010x}",
            mq_addr.offset(),
            registered.offset()
        );
        let activity = exec.queue_activity(mq_addr).unwrap_or_else(|| {
            panic!(
                "{shim}: queue {:#010x} was not initialized by osCreateMesgQueue",
                mq_addr.offset()
            )
        });
        if exclusive {
            assert!(
                activity.is_exclusively_idle(),
                "{shim}: initialization queue {:#010x} is shared or not idle: {activity:?}",
                mq_addr.offset()
            );
        }
        message
    })
}

fn start_controller_poll(
    mq_addr: RdramAddr,
    kind: ControllerPollKind,
    channels: usize,
) -> Result<(), DeviceFault> {
    let _ = controller_completion_message(
        mq_addr,
        false,
        match kind {
            ControllerPollKind::Query => "osContStartQuery_recomp",
            ControllerPollKind::Read => "osContStartReadData_recomp",
        },
    );
    crate::pi::start_live_controller_si_dma(
        fn64_runtime::SiDmaRequest {
            kind: kind.request(),
            dram_addr: RdramAddr::from_offset(0),
        },
        PendingSiCompletionOwner::OsEvent,
        controller_pif_command(kind, channels),
    )
}

/// `osContGetQuery(OSContStatus *data)` -- ONE argument, `a0`=data
/// (`ctx->r4`), returns void. Byte-verified against the OoT decomp
/// (`oot-decomp/src/libultra/io/contquery.c:31`,
/// `void osContGetQuery(OSContStatus* data)`) and its real call site
/// `PadSetup_Init` (`oot-decomp/src/libu64/padsetup.c:19`,
/// `osContGetQuery(status)` where `status = padMgr->padStatus`, an
/// `OSContStatus[MAXCONTROLLERS]` array). The generated call site confirms
/// the shape: `funcs_55.c:2193` sets only `$a0` (`ctx->r4 = ctx->r16`, the
/// `padStatus` pointer) and leaves `$a1` UNSET -- a prior wave's
/// `(int channel, OSContStatus* data)` signature read the data pointer from
/// the stale `$a1`/`ctx->r5` (garbage left by the preceding `osRecvMesg`
/// whose asm 0x800CD438 sets `$a1 = 0`), then dereferenced it: a real
/// EXC_BAD_ACCESS deep in `Main -> PadMgr_Init -> PadSetup_Init` on OoT's
/// first controller-status probe, which is why boot never yielded again
/// after DmaMgr delivered the code-segment DMA (thread 3 died mid-C, before
/// the next shim/yield).
///
/// Fills one entry per channel in the Controller Manager's active prefix.
/// The public `osContSetCh` manual specifies the default as
/// `MAXCONTROLLERS` and permits callers to allocate a smaller array after
/// reducing the count. Each
/// 4-byte entry is `{type: u16 @0, status: u8 @2, errno: u8 @3}`
/// (`oot-decomp/include/ultra64/controller.h:121`). The game reads these
/// back with `MEM_HU`/`MEM_BU` (`funcs_55.c:2205/2214`:
/// `MEM_BU(reg,3)`=errno, `MEM_HU(reg,0)`=type, compared `== 0x0005`
/// = `CONT_TYPE_NORMAL`), whose `^2`/`^3` sub-word swizzle
/// (`refs/N64RecompSource/include/recomp.h:104-108`) requires each logical
/// N64 struct byte at struct-offset `o` to live in the host buffer at
/// `(base + o) ^ 3` -- so a present port-0 standard controller must read
/// `type == 0x0005, errno == 0`, and absent ports 1-3 must read a non-zero
/// `errno` (`CONT_NO_RESPONSE_ERROR = 0x08`,
/// `oot-decomp/include/ultra64/controller.h:66`, the value
/// `CHNL_ERR(no-response) = (0x80 >> 4)` yields) so `PadSetup_Init`'s
/// `switch (status[i].errno)` skips them.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osContGetQuery_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osContGetQuery_recomp", || {
        // SAFETY: the ABI grants exclusive context access during this call.
        let ctx = unsafe { &mut *ctx };
        let channels = completed_controller_packet(ControllerPollKind::Query);
        let out = GuestDestination::new("osContGetQuery_recomp", ctx.r4, channels.len() * 4);
        let (_, statuses) = controller_statuses(&channels);
        // SAFETY: the active guest is suspended and the completed prefix was admitted.
        unsafe { out.write(rdram, statuses[..channels.len()].as_flattened()) };
    })
}

fn controller_statuses(channels: &[CompletedControllerChannel]) -> (u8, [[u8; 4]; MAXCONTROLLERS]) {
    let mut mask = 0;
    let mut statuses = [[0; 4]; MAXCONTROLLERS];
    for (port, channel) in channels.iter().enumerate() {
        let [type_lo, type_hi, status, _] = channel.response;
        statuses[port] = if channel.error != 0 || status & fn64_runtime::si::CONT_ABSENT != 0 {
            [0, 0, 0, CONT_NO_RESPONSE_ERROR]
        } else {
            mask |= 1 << port;
            [type_hi, type_lo, status, 0]
        };
    }
    (mask, statuses)
}

/// `CONT_NO_RESPONSE_ERROR` (`oot-decomp/include/ultra64/controller.h:66`):
/// the `OSContStatus.errno` value an absent/non-responding controller port
/// reports (`CHNL_ERR` of a PIF no-response = `(CHNL_ERR_NORESP=0x80) >> 4`).
const CONT_NO_RESPONSE_ERROR: u8 = 0x08;

/// `osContGetReadData(OSContPad *pad) -> void` -- `a0`=`ctx->r4`, the base of
/// an `OSContPad[MAXCONTROLLERS]` array (`padMgr->pads`, decomp
/// `oot-decomp/src/code/padmgr.c:364` `osContGetReadData(padMgr->pads)`).
/// This is the INPUT SEAM's game-facing half: the per-port button/stick state
/// a host harness fed via `PifModel::set_input` is sampled when the paired
/// timed SI/PIF transaction completes, and this getter copies that immutable
/// completed packet into the pad array the game reads each retrace.
///
/// ## OSContPad layout + swizzle (byte-cited)
///
/// `oot-decomp/include/ultra64/controller.h:127-132`:
/// `{ button: u16 @0x00, stick_x: s8 @0x02, stick_y: s8 @0x03, errno: u8 @0x04 }`,
/// `size = 0x06`. The decomp `osContGetReadData`
/// (`oot-decomp/src/libultra/io/contreaddata.c:22`) iterates all
/// `__osMaxControllers`, sets `errno = CHNL_ERR(read)` for each, and ONLY
/// fills `button`/`stick_x`/`stick_y` when `errno == 0` -- so a present
/// controller reports `errno == 0` + live input, an absent port reports a
/// nonzero `errno` (`CONT_NO_RESPONSE_ERROR = 0x08`) with the game leaving the
/// stale button/stick (padmgr then `bzero`s pads[1]/pads[3] anyway).
///
/// The game reads these fields back through the recomp memory macros
/// (`refs/N64RecompSource/include/recomp.h:104-108`): `button` via `MEM_HU`
/// (`^2` halfword swizzle), `stick_x`/`stick_y`/`errno` via `MEM_B`/`MEM_BU`
/// (`^3` byte swizzle). Storing each LOGICAL struct byte at host offset
/// `(base + o) ^ 3` satisfies both: the two bytes of the big-endian `button`
/// u16 land at `0^3 = 3` (hi) and `1^3 = 2` (lo), so a native `MEM_HU` read at
/// `0^2 = 2` recovers `hi<<8 | lo` -- identical to the `^3` per-byte store
/// `osContGetQuery_recomp` already uses for `OSContStatus`. A flat
/// (unswizzled) copy, which a prior WIP did, put every field at the wrong lane
/// and the game saw garbage/no input -- the exact fail this shim's test pins.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osContGetReadData_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osContGetReadData_recomp", || {
        // SAFETY: the ABI grants exclusive context access during this call.
        let ctx = unsafe { &mut *ctx };
        let channels = completed_controller_packet(ControllerPollKind::Read);
        let out = GuestDestination::new("osContGetReadData_recomp", ctx.r4, channels.len() * 6);
        let base_addr = out.start().offset();
        // Diagnostic (opt-in via FN64_TRACE_CONT): proves PadMgr actually polls
        // input, and echoes what port-0 state the game is about to see -- the
        // observable evidence a scripted press reaches the game.
        if controller_trace_enabled() {
            if let Some(p0) = channels.first() {
                eprintln!(
                    "[fn64-abi] osContGetReadData(pad@{base_addr:#x}): port0 button={:#06x} stick=({},{})",
                    u16::from_be_bytes([p0.response[0], p0.response[1]]),
                    p0.response[2] as i8,
                    p0.response[3] as i8,
                );
            }
        }
        let mut pads = [[0; 6]; MAXCONTROLLERS];
        for (pad, channel) in pads.iter_mut().zip(&channels) {
            if channel.error == 0 {
                pad[..4].copy_from_slice(&channel.response);
            } else {
                pad[4] = CONT_NO_RESPONSE_ERROR;
            }
        }
        // SAFETY: no guest code runs during the admitted completed-prefix write.
        unsafe { out.write(rdram, pads[..channels.len()].as_flattened()) };
    })
}

fn controller_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| crate::diag_env::diag_env_present("FN64_TRACE_CONT"))
}

/// `osContInit(OSMesgQueue *mq, u8 *bitpattern, OSContStatus *data) -> s32`
/// -- `a0`=mq (`ctx->r4`), `a1`=bitpattern (`ctx->r5`), `a2`=data
/// (`ctx->r6`). Public libultra manual's documented one-time controller-
/// manager bring-up: probes all 4 ports and sets one bit per populated
/// port in `*bitpattern`. The supplied queue must be the initialized,
/// unshared `OS_EVENT_SI` target. The call blocks internally and publishes
/// both outputs only after the fabric executes the four-channel PIF query,
/// clears SI busy, raises MI SI, and posts completion. Function-table slot only
/// (`recomp_overlays.inl:2918`), reached from `PadMgr_Init`
/// (BOOT-PLAN.md rung 15's forcing-function call) -- implemented for real
/// against `PifModel`'s "port 0 populated, 1-3 absent" model
/// (`si.rs`'s module doc, this task's explicit scope).
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osContInit_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osContInit_recomp", || {
        // SAFETY: the ABI gives this shim exclusive access to its calling context.
        let ctx = unsafe { &mut *ctx };
        if with_host(|host| host.controller_manager.initialized) {
            // The public Controller Manager manual specifies that only the first
            // call initializes the manager; later calls do not rewrite caller
            // buffers or reset an `osContSetCh` selection.
            ctx.r2 = 0;
            return;
        }
        let mq_addr = RdramAddr::from_gpr(ctx.r4);
        let completion_message = controller_completion_message(mq_addr, true, "osContInit_recomp");
        let bitmap = GuestDestination::new("osContInit_recomp", ctx.r5, 1);
        let data = GuestDestination::new("osContInit_recomp", ctx.r6, MAXCONTROLLERS * 4);
        assert!(
            with_host(|host| host.controller_manager.initialize()),
            "osContInit_recomp: Controller Manager initialization raced after queue validation"
        );
        match start_controller_poll(mq_addr, ControllerPollKind::Query, MAXCONTROLLERS) {
            Ok(()) => {}
            Err(DeviceFault::SiBusy) => {
                with_host(|host| host.controller_manager = ControllerManagerState::default());
                ctx.r2 = u64::MAX;
                return;
            }
            Err(error) => panic!("osContInit_recomp: SI request failed: {error}"),
        }

        let delivered = match suspend_active_coroutine(Yield::BlockOnRecv {
            mq_addr,
            may_block: true,
        }) {
            Resume::Delivered(message) => message,
            other => panic!("osContInit_recomp: synchronous SI wait resumed with unexpected {other:?}"),
        };
        assert_eq!(
            delivered, completion_message,
            "osContInit_recomp: private queue delivered a non-SI-transaction message"
        );

        let channels = completed_controller_packet(ControllerPollKind::Query);
        assert_eq!(
            channels.len(),
            MAXCONTROLLERS,
            "osContInit_recomp: completed initialization did not probe all four ports"
        );
        let (mask, statuses) = controller_statuses(&channels);
        // SAFETY: both spans were admitted before initialization. The process
        // allocation is stable across suspension and no borrow crossed the wait.
        unsafe {
            data.write(rdram, statuses.as_flattened());
            bitmap.write(rdram, &[mask]);
        }
        ctx.r2 = 0;
    })
}

/// `osContSetCh(u8 ch) -> s32` -- `a0`=`ctx->r4`. Public libultra manual:
/// restricts subsequent controller-manager polling to ports `0..ch`. The
/// manual also requires `osContInit` first: a premature call leaves the
/// manager at its default `MAXCONTROLLERS`, and `ch` may not exceed four.
/// This manager policy is separate from `PifModel`'s physical port state, so
/// an explicit raw PIF packet can still address a channel outside the
/// high-level polling prefix. The manual's approximate per-channel polling
/// savings are not an exact cycle formula; `DeviceFabric` retains its explicit
/// fixed SI compatibility latency, so timing parity for this selector remains
/// unverified. Function-table slot only
/// (`recomp_overlays.inl:2958`), reached from `PadMgr_Init`.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osContSetCh_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osContSetCh_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let channels = (ctx.r4 & 0xFF) as u8;
        with_host(|host| host.controller_manager.set_channels(channels));
        ctx.r2 = 0;
    })
}

/// `osContStartQuery(OSMesgQueue *mq) -> s32` -- `a0`=`ctx->r4`. Public
/// libultra manual: kicks off an async PIF status-query DMA, posting
/// completion to `mq`. It enters the same timed SI fabric as raw register and
/// `__osSiRawStartDma` starts; no queue message or MI bit appears before the
/// deadline. Function-table slot only
/// (`recomp_overlays.inl:2933`), reached from `PadMgr_Init`/its polling
/// thread body (BOOT-PLAN.md rung 15).
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osContStartQuery_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osContStartQuery_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let mq_addr = RdramAddr::from_gpr(ctx.r4);
        let channels = with_host(|host| {
            assert!(
                host.controller_manager.initialized,
                "osContStartQuery_recomp: osContInit must initialize the Controller Manager first"
            );
            host.controller_manager.channels()
        });
        ctx.r2 = match start_controller_poll(mq_addr, ControllerPollKind::Query, channels) {
            Ok(()) => 0,
            Err(DeviceFault::SiBusy) => u64::MAX,
            Err(error) => panic!("osContStartQuery_recomp: {error}"),
        };
    })
}

/// `osContStartReadData(OSMesgQueue *mq) -> s32` -- same shape/reasoning as
/// `osContStartQuery_recomp` (Public libultra manual's paired async
/// button/stick-read DMA kickoff). The active channel prefix is encoded into
/// device-owned PIF RAM at acceptance, and the response is sampled only at
/// the SI deadline; `osContGetReadData` decodes that completed image rather
/// than current host input. Function-table slot only
/// (`recomp_overlays.inl:2919`), reached from PadMgr's polling thread body.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osContStartReadData_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osContStartReadData_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let mq_addr = RdramAddr::from_gpr(ctx.r4);
        let channels = with_host(|host| {
            assert!(
                host.controller_manager.initialized,
                "osContStartReadData_recomp: osContInit must initialize the Controller Manager first"
            );
            host.controller_manager.channels()
        });
        ctx.r2 = match start_controller_poll(mq_addr, ControllerPollKind::Read, channels) {
            Ok(()) => 0,
            Err(DeviceFault::SiBusy) => u64::MAX,
            Err(error) => panic!("osContStartReadData_recomp: {error}"),
        };
    })
}

const PFS_ERR_NOPACK: u32 = 1;
const PFS_ERR_CONTRFAIL: u32 = 4;
const PFS_ERR_DEVICE: u32 = 11;
const MOTOR_INITIALIZED: u32 = 8;

fn rumble_error_code(error: fn64_runtime::RumbleError) -> u32 {
    match error {
        fn64_runtime::RumbleError::NoPak => PFS_ERR_NOPACK,
        fn64_runtime::RumbleError::WrongDevice => PFS_ERR_DEVICE,
    }
}

fn motor_record<const WRITE: bool>(shim: &'static str, raw: u64) -> guest_span::GuestSpan<WRITE> {
    let record = guest_span::GuestSpan::new(shim, raw, 12);
    if !record.start().offset().is_multiple_of(4) {
        crate::guest_crash::raise_guest_fault(shim, format!("{shim}: unaligned OSPfs record {raw:#x}"));
    }
    record
}

/// `osMotorInit(OSMesgQueue *mq, OSPfs *pfs, int channel) -> s32`.
/// Public `os_motor.h` defines the signature and `MOTOR_INITIALIZED`; the
/// function manual defines `PFS_ERR_NOPACK` and `PFS_ERR_DEVICE`. Successful
/// initialization records the documented OSPfs status/queue/channel prefix.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osMotorInit_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osMotorInit_recomp", || {
        // SAFETY: the ABI grants exclusive context access during this call.
        let ctx = unsafe { &mut *ctx };
        let queue = ctx.r4 as u32;
        let pfs: GuestDestination = motor_record("osMotorInit_recomp", ctx.r5);
        let channel = ctx.r6 as usize;
        match with_executor(|exec| exec.init_motor(channel)) {
            Ok(()) => {
                let fields = [MOTOR_INITIALIZED, queue, channel as u32].map(u32::to_be_bytes);
                // SAFETY: the active shim exclusively owns the admitted record during this copy.
                unsafe { pfs.write(rdram, fields.as_flattened()) };
                ctx.r2 = 0;
            }
            Err(error) => ctx.r2 = rumble_error_code(error) as u64,
        }
    })
}

unsafe fn motor_access(rdram: *mut u8, ctx: &mut RecompContext, shim: &'static str) {
    let pfs: GuestSource = motor_record(shim, ctx.r4);
    let active = match ctx.r5 as u32 {
        0 => false,
        1 => true,
        access => panic!("__osMotorAccess_recomp: invalid MOTOR access value {access}"),
    };
    let mut record = [0; 12];
    // SAFETY: all three aligned words were admitted and no guest code runs during this copy.
    unsafe { pfs.read_into(rdram, &mut record) };
    let (words, _) = record.as_chunks::<4>();
    let status = u32::from_be_bytes(words[0]);
    assert!(
        status & MOTOR_INITIALIZED != 0,
        "__osMotorAccess_recomp: OSPfs was not initialized by osMotorInit"
    );
    let channel = u32::from_be_bytes(words[2]) as usize;
    // The libultra manual: `osMotorStart` checks no Rumble Pak status, and
    // after a removal and reinsertion the motor cannot run until `osMotorInit`
    // is called again. `PFS_ERR_CONTRFAIL` is the only error it documents.
    if !with_executor(|exec| exec.pif().motor_ready(channel)) {
        ctx.r2 = u64::from(PFS_ERR_CONTRFAIL);
        return;
    }
    ctx.r2 = match with_executor(|exec| exec.set_rumble(channel, active)) {
        Ok(()) => {
            crate::record_controller_operation(
                channel,
                fn64_runtime::ControllerOperationDevice::RumblePak,
                fn64_runtime::ControllerOperationKind::Control,
            );
            0
        }
        Err(error) => rumble_error_code(error) as u64,
    };
}

/// `__osMotorAccess(OSPfs *pfs, s32 accesslib) -> s32`. Public `os_motor.h`
/// defines `MOTOR_START = 1`, `MOTOR_STOP = 0`, and exposes `osMotorStart`/
/// `osMotorStop` as macros over this entry point.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn __osMotorAccess_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__osMotorAccess_recomp", || {
        // SAFETY: the ABI grants exclusive access to this context.
        let ctx = unsafe { &mut *ctx };
        // SAFETY: the ABI supplies live RDRAM for the synchronous record read.
        unsafe { motor_access(rdram, ctx, "__osMotorAccess_recomp") };
    })
}

/// Callable form of the public `osMotorStart(pfs)` macro.
///
/// # Safety
/// `rdram` and `ctx` must satisfy the recompiler ABI contract and name a valid `OSPfs`.
#[no_mangle]
pub unsafe extern "C" fn osMotorStart_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osMotorStart_recomp", || {
        // SAFETY: the ABI grants exclusive access to this context.
        let ctx = unsafe { &mut *ctx };
        ctx.r5 = 1;
        // SAFETY: the ABI supplies live RDRAM for the synchronous record read.
        unsafe { motor_access(rdram, ctx, "osMotorStart_recomp") };
    })
}

/// Callable form of the public `osMotorStop(pfs)` macro.
///
/// # Safety
/// `rdram` and `ctx` must satisfy the recompiler ABI contract and name a valid `OSPfs`.
#[no_mangle]
pub unsafe extern "C" fn osMotorStop_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osMotorStop_recomp", || {
        // SAFETY: the ABI grants exclusive access to this context.
        let ctx = unsafe { &mut *ctx };
        ctx.r5 = 0;
        // SAFETY: the ABI supplies live RDRAM for the synchronous record read.
        unsafe { motor_access(rdram, ctx, "osMotorStop_recomp") };
    })
}

// A restored runtime gate starts an empty suffix at the saved global ordinal.
// Keep the prefix so per-port counts and digest evidence stay absolute.
#[derive(Clone, Copy, Default)]
pub(crate) struct PollProgress {
    pub reads: [fn64_runtime::ControllerReadOrdinal; 4],
    pub last: Option<fn64_runtime::CommittedControllerPoll>,
    pub count: u64,
}

impl AuthoritativePollState {
    fn progress(&self) -> PollProgress {
        use fn64_runtime::{ControllerPort, ControllerReadOrdinal};
        let absolute = |port: ControllerPort, ordinal: ControllerReadOrdinal| {
            ControllerReadOrdinal::new(self.prefix.reads[port.index()].get() + ordinal.get())
        };
        let last = self.polls.last_committed().map(|mut poll| {
            poll.port_read_ordinals = ControllerPort::ALL
                .map(|port| absolute(port, poll.port_read_ordinals[port.index()]));
            poll
        });
        PollProgress {
            reads: ControllerPort::ALL
                .map(|port| absolute(port, self.polls.port_read_ordinal(port))),
            last: last.or(self.prefix.last),
            count: self.prefix.count + self.polls.committed_polls(),
        }
    }
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[derive(Clone, Copy)]
pub(crate) struct PollCheckpoint {
    pub next: fn64_runtime::ControllerPollOrdinal,
    progress: PollProgress,
    wait: Option<fn64_runtime::ControllerInputWait>,
    target: Option<u64>,
    hle_stepped_before_wait: bool,
}

#[cfg(feature = "dynamic-mapped-runtime")]
impl AuthoritativeControllerInput {
    pub(crate) fn checkpoint(&self) -> Result<PollCheckpoint, save_state::SaveStateError> {
        use save_state::SaveStateError;
        if SESSION_EPOCH.get() != self.session_epoch {
            return Err(SaveStateError::Incompatible("the rollback session ended"));
        }
        with_authoritative_polls(|state| {
            if state.polls.failure().is_some() {
                return Err(SaveStateError::Incompatible("the input source failed"));
            }
            if state.polls.is_latched() || state.gate_hold.is_some() {
                return Err(SaveStateError::Busy("an SI poll is being committed"));
            }
            Ok(PollCheckpoint {
                next: state.polls.next_ordinal(),
                progress: state.progress(),
                wait: state.wait,
                target: held_controller_time_target(),
                hle_stepped_before_wait: state.hle_stepped_before_wait,
            })
        })
        .ok_or(SaveStateError::Incompatible("no authoritative input gate"))?
    }

    pub(crate) fn rewind(
        &self,
        saved: PollCheckpoint,
        source: Box<dyn fn64_runtime::ControllerInputSource>,
    ) {
        AUTHORITATIVE_POLLS.with_borrow_mut(|slot| {
            // host-invariant: the live input guard preflighted this same gate without yielding.
            let state = slot.as_mut().expect("checked authoritative input gate");
            state.polls = fn64_runtime::AuthoritativeControllerPolls::new(
                source,
                state.polls.session(),
                state.polls.ports(),
                saved.next,
            )
            // host-invariant: the installed gate already validated its fixed port set.
            .expect("installed gate has at least one seat");
            state.prefix = saved.progress;
            state.wait = saved.wait;
            state.gate_hold = None;
            state.hle_stepped_before_wait = saved.hle_stepped_before_wait;
            HELD_TIME_TARGET.set(saved.target);
        });
    }
}

pub(crate) fn with_committed_poll_gate<R>(
    read: impl FnOnce(&fn64_runtime::AuthoritativeControllerPolls, PollProgress) -> R,
) -> Result<R, crate::SimulationStateDigestError> {
    use crate::SimulationStateDigestError::*;
    AUTHORITATIVE_POLLS.with(|cell| {
        let state = cell.try_borrow().map_err(|_| UncommittedBoundary)?;
        let state = state.as_ref().ok_or(NoAuthoritativeInput)?;
        let polls = &state.polls;
        if let Some(error) = polls.failure() {
            return Err(InputFailed(error));
        }
        if let Some(wait) = state.wait {
            return Err(Waiting(wait));
        }
        if polls.is_latched()
            || held_controller_time_target().is_some()
            || state.gate_hold.is_some()
            || state.hle_stepped_before_wait
        {
            return Err(UncommittedBoundary);
        }
        Ok(read(polls, state.progress()))
    })
}

#[cfg(test)]
mod accessory_swap_tests;
#[cfg(test)]
mod netplay_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn read_override_samples_each_completed_poll_and_restores_live_controllers() {
    use fn64_runtime::{ContInput, PortState};

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(2, PortState::StandardControllerRumblePak);
    set_controller_state(0, 0x4000, 5, 6);
    let poll = || {
        let mut packet = controller_pif_command(ControllerPollKind::Read, 4);
        let events = crate::pi::with_pi_dma("scripted poll", |pi_dma| {
            execute_controller_pif(Cycles::new(11), &mut packet, pi_dma)
        });
        let ports: Vec<_> = events
            .controller_operations
            .into_iter()
            .map(|e| {
                assert_eq!(
                    e.device,
                    fn64_runtime::ControllerOperationDevice::StandardController
                );
                assert_eq!(e.operation, fn64_runtime::ControllerOperationKind::Read);
                e.port
            })
            .collect();
        (packet, ports)
    };
    let mut ordinal = [0; 4];
    let guard = ControllerReadOverride::install([true, true, true, false], move |port| {
        let n = &mut ordinal[port.index()];
        let input = if *n == 1 {
            ContInput {
                button: 0x8000,
                stick_x: -7,
                stick_y: 8,
            }
        } else {
            ContInput::default()
        };
        *n += 1;
        input
    });
    let mut query = controller_pif_command(ControllerPollKind::Query, 4);
    let queried = crate::pi::with_pi_dma("scripted query", |pi_dma| {
        execute_controller_pif(Cycles::new(11), &mut query, pi_dma)
    });
    assert!(queried.controller_operations.is_empty());
    // All three transactions complete at one guest instant, without a host
    // step to apply the press or release between successful SI reads.
    for expected in [[0; 4], [0x80, 0, 249, 8], [0; 4]] {
        let (packet, ports) = poll();
        assert_eq!(ports, [0, 1, 2]);
        for offset in [3, 10, 17] {
            assert_eq!(&packet[offset..offset + 4], &expected);
        }
    }
    set_controller_state(0, 0x2000, -5, 3);
    drop(guard);
    let (packet, ports) = poll();
    assert_eq!(ports, [0, 2]);
    assert_eq!(&packet[3..7], &[0x20, 0, 251, 3]);
    assert_eq!(
        with_executor(|e| e.pif().port_state(2)),
        PortState::StandardControllerRumblePak
    );
}

#[cfg(test)]
mod span_tests {
    use super::*;
    use crate::test_support::{ctx_with, spawn_test_thread};
    use fn64_runtime::RdramView;

    const END: u64 = 0x8000_0080;
    const QUEUE: u64 = 0x8000_0008;

    fn setup() {
        with_host(|host| host.runtime_rdram_len = 0x80);
        let queue = RdramAddr::from_gpr(QUEUE);
        with_executor(|exec| {
            exec.create_mesg_queue(queue, 1);
            exec.set_event_mesg(OS_EVENT_SI, queue, 0xcafe);
        });
    }

    fn rejected(
        rdram: &mut [u8],
        mut ctx: RecompContext,
        shim: unsafe extern "C" fn(*mut u8, *mut RecompContext),
    ) {
        let before = rdram.to_vec();
        let base = rdram.as_mut_ptr();
        spawn_test_thread(1, 10, move || {
            // SAFETY: the test owns the backing, including guard bytes, through this step.
            unsafe { shim(base, &mut ctx) };
        });
        let crash = crate::try_run_one_step().expect_err("invalid guest span must fault");
        assert!(crash.message.contains("RDRAM") || crash.message.contains("aligned"), "{crash}");
        assert_eq!(rdram, before);
    }

    #[test]
    fn controller_outputs_admit_only_complete_prefixes() {
        for (kind, stride, shim) in [
            (ControllerPollKind::Query, 4, osContGetQuery_recomp as unsafe extern "C" fn(_, _)),
            (ControllerPollKind::Read, 6, osContGetReadData_recomp),
        ] {
            for count in [1, 3, 4] {
                setup();
                with_host(|host| assert!(host.controller_manager.initialize()));
                let queue = RdramAddr::from_gpr(QUEUE);
                start_controller_poll(queue, kind, count).unwrap();
                crate::advance_virtual_time(crate::next_device_deadline().unwrap());
                let mut rdram = [0xa5; 0x84];
                let start = END - (count * stride) as u64;
                let mut ctx = ctx_with(start, 0, 0);
                // SAFETY: the completed prefix ends exactly at the test's guest limit.
                unsafe { shim(rdram.as_mut_ptr(), &mut ctx) };
                let view = RdramView::from_storage(&rdram);
                assert_eq!(view.read_u8(RdramAddr::from_gpr(start - 1)), 0xa5);
                assert_ne!(view.read_u8(RdramAddr::from_gpr(END - 1)), 0xa5);
                assert_eq!(&rdram[0x80..], &[0xa5; 4]);
                rdram.fill(0x5a);
                rejected(&mut rdram, ctx_with(start + 1, 0, 0), shim);
                crate::teardown_and_reset_session();
            }
        }
    }

    #[test]
    fn init_checks_both_outputs_before_starting_si() {
        for (mask, statuses) in [(END, END - 16), (END - 17, END - 15)] {
            setup();
            let mut rdram = [0xa5; 0x84];
            rejected(&mut rdram, ctx_with(QUEUE, mask, statuses), osContInit_recomp);
            assert!(!with_host(|host| host.controller_manager.initialized));
            assert!(crate::copy_device_trace().is_empty());
            crate::teardown_and_reset_session();
        }
        setup();
        let mut rdram = [0xa5; 0x84];
        let base = rdram.as_mut_ptr();
        spawn_test_thread(1, 10, move || {
            let mut ctx = ctx_with(QUEUE, END - 17, END - 16);
            // SAFETY: both outputs are within the live test buffer through completion.
            unsafe { osContInit_recomp(base, &mut ctx) };
        });
        assert!(crate::run_one_step());
        assert_eq!(rdram, [0xa5; 0x84]);
        crate::advance_virtual_time(crate::next_device_deadline().unwrap());
        crate::run_to_idle();
        let view = RdramView::from_storage(&rdram);
        assert_eq!(view.read_u8(RdramAddr::from_gpr(END - 18)), 0xa5);
        assert_eq!(view.read_u8(RdramAddr::from_gpr(END - 17)), 1);
        assert_eq!(view.read_u8(RdramAddr::from_gpr(END - 1)), CONT_NO_RESPONSE_ERROR);
        assert_eq!(&rdram[0x80..], &[0xa5; 4]);
        crate::teardown_and_reset_session();
    }

    #[test]
    fn motor_record_requires_twelve_aligned_bytes() {
        for (addr, limit) in [(END - 12, 0x7f), (END - 13, 0x80)] {
            for init in [true, false] {
                let mut rdram = [0xa5; 0x84];
                setup();
                set_controller_port_state(0, fn64_runtime::PortState::StandardControllerRumblePak);
                let mut ctx = ctx_with(QUEUE, END - 12, 0);
                // SAFETY: the aligned record ends exactly at the current limit.
                unsafe { osMotorInit_recomp(rdram.as_mut_ptr(), &mut ctx) };
                assert_eq!(ctx.r2, 0);
                assert_eq!(rdram[0x73], 0xa5);
                assert_eq!(&rdram[0x80..], &[0xa5; 4]);
                with_executor(|exec| exec.set_rumble(0, init).unwrap());
                with_host(|host| host.runtime_rdram_len = limit);
                if init {
                    rdram.fill(0x5a);
                    rejected(&mut rdram, ctx_with(QUEUE, addr, 0), osMotorInit_recomp);
                } else {
                    rejected(&mut rdram, ctx_with(addr, 1, 0), __osMotorAccess_recomp);
                }
                assert_eq!(rumble_active(0), init);
                crate::teardown_and_reset_session();
            }
        }
    }

    #[test]
    fn raw_si_rejects_short_block_with_and_without_probe() {
        for probe in [false, true] {
            for direction in [0, 1] {
                let mut rdram = [0xa5; 0x84];
                with_host(|host| host.runtime_rdram_len = 0x80);
                let mut ctx = ctx_with(direction, END - 63, 0);
                let base = rdram.as_mut_ptr();
                spawn_test_thread(1, 10, move || {
                    // SAFETY: backing includes a guard word beyond the announced guest limit.
                    unsafe {
                        if probe {
                            let _ = admit_raw_si_block(base, &ctx, true);
                        } else {
                            __osSiRawStartDma_recomp(base, &mut ctx);
                        }
                    }
                });
                let crash = crate::try_run_one_step().expect_err("short SI block must fault");
                assert!(crash.message.contains("exceeds RDRAM"), "{crash}");
                assert!(crate::copy_device_trace().is_empty());
                assert_eq!(rdram, [0xa5; 0x84]);
                crate::teardown_and_reset_session();
            }
        }
    }
}
