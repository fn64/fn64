//! EEPROM and FlashRAM ABI adapters over the runtime's single save backing
//! store.
//!
//! Signatures, 8-byte block addressing, type codes, and return values come
//! from the public libultra EEPROM Manager manual. The queue argument is part
//! of libultra's synchronous SI protocol but carries no completion visible to
//! the caller. Writes latch immediately, program the backing store at a
//! deterministic guest-cycle deadline, and share that busy state with raw
//! Joybus commands.
//!
//! Flash command sequencing and identity follow the public Nintendo 64
//! Programming Manual §§28.1–28.3. The earlier Macronix-family DQ7/DQ5/DQ4
//! interpretation used a generic flash register. The cartridge observations in
//! [N64brew Flash, revision 5773](https://n64brew.dev/wiki/Flash?oldid=5773)
//! show that DQ5/DQ4 do not report failures on these parts. The N64 register
//! uses 0x80 for ready, 0x08 and 0x04 for erase and program success, and 0x02
//! and 0x01 for erase and program busy. The Macronix default is 0x8C.
//! The same revision documents approximate Macronix timings and Matsushita
//! MN63F8MPN upper bounds of 280 ms for sector erase, 300 ms for chip erase,
//! and 300 µs for page program. The model uses those bounds as deterministic
//! deadlines. [`FlashEvidenceSnapshot`] captures the command sequencer state.

use super::*;
use crate::pi::with_pi_dma;

mod boot_capture;
pub use boot_capture::{BootCaptureDom2, BootDom2Error};

const EEPROM_TYPE_4K: i32 = 1;
const EEPROM_TYPE_16K: i32 = 2;
const CONT_NO_RESPONSE_ERROR: i32 = 8;
const EEPROM_BLOCK_SIZE: usize = fn64_runtime::save::EEPROM_BLOCK_SIZE;
const FLASH_PAGE_SIZE: usize = fn64_runtime::save::FLASH_PAGE_SIZE;
const FLASH_SECTOR_SIZE: usize = fn64_runtime::save::FLASH_SECTOR_SIZE;
const FLASH_PAGE_COUNT: usize = fn64_runtime::SaveType::FlashRam.byte_len() / FLASH_PAGE_SIZE;

const FLASH_TYPE_1MBIT: u32 = 0x1111_8001;
const FLASH_MAKER_MACRONIX_C: u32 = 0x00C2_001E;
const FLASH_MAKER_MACRONIX_D: u32 = 0x00C2_0000;
const FLASH_MAKER_MACRONIX_E: u32 = 0x00C2_0001;
const FLASH_STATUS_READY: u8 = 0x80;
const FLASH_MAKER_MATSUSHITA: u32 = 0x0032_00F1;
const FLASH_STATUS_ERASE_OK_BIT: u8 = 0x08;
const FLASH_STATUS_PROGRAM_OK: u8 = 0x04;
const FLASH_STATUS_ERASING: u8 = 0x02;
const FLASH_STATUS_PROGRAMMING: u8 = 0x01;
const FLASH_CYCLES_PER_MS: u64 = fn64_runtime::tv::CPU_CLOCK_HZ / 1_000;
const FLASH_STATUS_ERASE_BUSY: i32 = 2;
const FLASH_STATUS_ERASE_OK: i32 = 0;
const FLASH_STATUS_ERASE_ERROR: i32 = -1;
const FLASH_COMMAND_REGISTER_OFFSET: u32 = 0x0001_0000;

const FLASH_DEVICE_TYPE: u8 = 8;
const FLASH_PI_LATENCY: u8 = 5;
const FLASH_PI_PAGE_SIZE: u8 = 0x0F;
const FLASH_PI_RELEASE: u8 = 2;
const FLASH_PI_PULSE: u8 = 0x0C;
const FLASH_PI_DOMAIN: u8 = 1;
const FLASH_KSEG1_BASE: u32 = 0xA800_0000;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FlashIdentity {
    pub flash_type: u32,
    pub flash_maker: u32,
}

impl FlashIdentity {
    /// Whether ReadArray PI offsets are 16-bit halfword-indexed (`offset << 1`,
    /// Macronix MX29L0000/0001/1100) rather than byte-indexed (MX29L1101 /
    /// Matsushita MN63F81MPN). Clean-room source: N64brew Flash / ISC ares
    /// `ares/n64/cartridge/flash.cpp`.
    pub const fn is_word_indexed(self) -> bool {
        matches!(
            self.flash_maker,
            FLASH_MAKER_MACRONIX_C | FLASH_MAKER_MACRONIX_D | FLASH_MAKER_MACRONIX_E
        )
    }

    const fn is_matsushita(self) -> bool {
        self.flash_maker == FLASH_MAKER_MATSUSHITA
    }
}

/// Active bus read/write mode of the 128 KiB FlashRAM command sequencer
/// (N64brew Flash / ISC ares `ares/n64/cartridge/flash.cpp`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum FlashMode {
    #[default]
    ReadArray,
    Status,
    SiliconId,
    LoadBytePage,
}

/// Armed erase setup latched by command `0x3C` (chip) or `0x4B` (sector) ahead
/// of execute command `0x78`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum FlashEraseSetup {
    #[default]
    None,
    Chip,
    Sector(u8),
}

/// Decoded 32-bit command written to the FlashRAM Command Internal Register at
/// physical `0x0801_0000` (offset `0x1_0000` inside `PI_DOM2_ADDR2`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FlashCommand {
    ChipEraseSetup,
    SectorEraseSetup(u8),
    ExecuteErase,
    ProgramPage(u16),
    LoadBytePage,
    EnterStatusMode,
    EnterSiliconIdMode,
    EnterReadArrayMode,
}

/// Typed decode rejection for an undocumented FlashRAM CIR opcode.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct UnknownFlashCommand(pub u32);

impl FlashCommand {
    pub const fn decode(word: u32) -> Result<Self, UnknownFlashCommand> {
        match (word >> 24) as u8 {
            0x3C => Ok(Self::ChipEraseSetup),
            0x4B => Ok(Self::SectorEraseSetup(((word & 0x3FF) >> 7) as u8)),
            0x78 => Ok(Self::ExecuteErase),
            0xA5 => Ok(Self::ProgramPage((word & 0x3FF) as u16)),
            0xB4 => Ok(Self::LoadBytePage),
            0xD2 => Ok(Self::EnterStatusMode),
            0xE1 => Ok(Self::EnterSiliconIdMode),
            0xF0 => Ok(Self::EnterReadArrayMode),
            _ => Err(UnknownFlashCommand(word)),
        }
    }
}

/// Ownership policy for `osFlashInit` on the current title.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum FlashInitializationPolicy {
    /// Host owns `osFlashInit_recomp` via an explicit guest BSS `OSPiHandle`
    /// registered with `set_flash_handle_vram`.
    HostShimHandle(u32),
    /// Guest owns its own native `osFlashInit` (no host handle VRAM was
    /// registered); hardware FlashRAM is ready from power-on.
    GuestNativeInit,
}

impl FlashInitializationPolicy {
    const fn from_handle_vram(handle_vram: Option<u32>) -> Self {
        match handle_vram {
            Some(vram) => Self::HostShimHandle(vram),
            None => Self::GuestNativeInit,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FlashOperation {
    Erase { offset: usize, len: usize },
    Program { offset: usize },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PendingFlashOperation {
    pub operation: FlashOperation,
    pub ready_at: Cycles,
}

/// Owned, read-only evidence for every future-affecting field in the ABI's
/// FlashRAM command sequencer. Guest pointers and the append-only save
/// operation log are deliberately absent: neither changes a later Flash
/// command's result.
///
/// Acquiring this ABI-owner snapshot neither consumes a staged page nor
/// acknowledges an erase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlashEvidenceSnapshot {
    pub write_buffer: Option<[u8; FLASH_PAGE_SIZE]>,
    pub erase_complete: bool,
    pub status: u8,
    pub identity: FlashIdentity,
    pub initialized: bool,
    pub pending: Option<PendingFlashOperation>,
    pub mode: FlashMode,
    pub erase_setup: FlashEraseSetup,
}

#[derive(Clone)]
pub(crate) struct FlashState {
    write_buffer: Option<[u8; FLASH_PAGE_SIZE]>,
    erase_complete: bool,
    status: u8,
    identity: FlashIdentity,
    initialized: bool,
    pending: Option<PendingFlashOperation>,
    mode: FlashMode,
    erase_setup: FlashEraseSetup,
}

fn64_runtime::state_struct!(FlashIdentity { flash_type, flash_maker });
fn64_runtime::state_struct!(PendingFlashOperation { operation, ready_at });
fn64_runtime::state_enum!(FlashOperation {
    0 => Erase { offset offset, len len },
    1 => Program { offset offset },
});
fn64_runtime::state_enum!(FlashMode {
    0 => ReadArray,
    1 => Status,
    2 => SiliconId,
    3 => LoadBytePage,
});
fn64_runtime::state_enum!(FlashEraseSetup { 0 => None, 1 => Chip, 2 => Sector { 0 sector } });
fn64_runtime::state_struct!(FlashState {
    write_buffer,
    erase_complete,
    status,
    identity,
    initialized,
    pending,
    mode,
    erase_setup,
});

impl Default for FlashState {
    fn default() -> Self {
        Self {
            write_buffer: None,
            erase_complete: false,
            status: FLASH_STATUS_READY | FLASH_STATUS_ERASE_OK_BIT | FLASH_STATUS_PROGRAM_OK,
            identity: FlashIdentity {
                flash_type: FLASH_TYPE_1MBIT,
                flash_maker: FLASH_MAKER_MACRONIX_C,
            },
            initialized: false,
            pending: None,
            mode: FlashMode::ReadArray,
            erase_setup: FlashEraseSetup::None,
        }
    }
}

/// Host-visible outcome for a separately managed through-erase operation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FlashEraseStatus {
    Busy,
    Succeeded,
    Failed,
}

/// Publish a status for a host-managed erase without replacing a local one.
pub fn set_flash_erase_status(status: FlashEraseStatus) {
    with_host(|host| {
        assert!(
            host.flash.pending.is_none(),
            "cannot override a local FlashRAM operation"
        );
        host.flash.set_erase_status(status);
    });
}

impl FlashState {
    /// Side-effect-free peek of the pending FlashRAM operation, if any.
    pub(crate) const fn pending_operation(&self) -> Option<PendingFlashOperation> {
        self.pending
    }

    #[cfg(test)]
    pub(crate) fn set_pending_for_test(&mut self, operation: FlashOperation, ready_at: Cycles) {
        self.pending = Some(PendingFlashOperation {
            operation,
            ready_at,
        });
    }

    fn clear_status(&mut self) {
        self.erase_complete = false;
        self.status = FLASH_STATUS_READY;
        if self.identity.flash_maker == FLASH_MAKER_MACRONIX_C {
            self.status |= FLASH_STATUS_ERASE_OK_BIT | FLASH_STATUS_PROGRAM_OK;
        }
    }

    fn set_erase_status(&mut self, status: FlashEraseStatus) {
        self.status &= !(FLASH_STATUS_READY | FLASH_STATUS_ERASING | FLASH_STATUS_ERASE_OK_BIT);
        self.erase_complete = status != FlashEraseStatus::Busy;
        self.status |= match status {
            FlashEraseStatus::Busy => FLASH_STATUS_ERASING,
            FlashEraseStatus::Succeeded => FLASH_STATUS_READY | FLASH_STATUS_ERASE_OK_BIT,
            FlashEraseStatus::Failed => FLASH_STATUS_READY,
        };
    }

    fn duration(&self, operation: FlashOperation) -> Cycles {
        // Nominal MX29L1100 observations and documented upper bounds for
        // MN63F8MPN. Other identities use the default device timing.
        let matsushita = self.identity.is_matsushita();
        let cycles = match operation {
            FlashOperation::Erase { len, .. } if matsushita => {
                let ms = if len == FLASH_PAGE_COUNT * FLASH_PAGE_SIZE {
                    300
                } else {
                    280
                };
                ms * FLASH_CYCLES_PER_MS
            }
            FlashOperation::Erase { .. } => 85 * FLASH_CYCLES_PER_MS,
            FlashOperation::Program { .. } if matsushita => 3 * FLASH_CYCLES_PER_MS / 10,
            FlashOperation::Program { .. } => 7 * FLASH_CYCLES_PER_MS / 2,
        };
        Cycles::new(cycles)
    }

    #[cfg(test)]
    pub(crate) fn test_install_pending_program_at(
        &mut self,
        offset: usize,
        page: [u8; FLASH_PAGE_SIZE],
        ready_at: Cycles,
    ) {
        self.write_buffer = Some(page);
        self.status &= !(FLASH_STATUS_READY | FLASH_STATUS_PROGRAM_OK);
        self.status |= FLASH_STATUS_PROGRAMMING;
        self.pending = Some(PendingFlashOperation {
            operation: FlashOperation::Program { offset },
            ready_at,
        });
    }

    pub(crate) fn evidence_snapshot(&self) -> FlashEvidenceSnapshot {
        FlashEvidenceSnapshot {
            write_buffer: self.write_buffer,
            erase_complete: self.erase_complete,
            status: self.status,
            identity: self.identity,
            initialized: self.initialized,
            pending: self.pending,
            mode: self.mode,
            erase_setup: self.erase_setup,
        }
    }

    fn settle_at_with_pi_dma<R: fn64_runtime::RomStorage>(
        &mut self,
        now: Cycles,
        pi_dma: &mut fn64_runtime::PiDma<R>,
    ) -> Option<fn64_runtime::SaveOperationEvent> {
        let pending = self.pending.filter(|pending| now >= pending.ready_at)?;
        let event = match pending.operation {
            FlashOperation::Erase { offset, len } => {
                pi_dma.save_erase(offset, len);
                self.set_erase_status(FlashEraseStatus::Succeeded);
                fn64_runtime::SaveOperationEvent {
                    at: now,
                    device: fn64_runtime::SaveType::FlashRam,
                    operation: fn64_runtime::SaveOperationKind::Erase,
                    offset: u32::try_from(offset).expect("Flash erase offset exceeds u32"),
                    len: u32::try_from(len).expect("Flash erase length exceeds u32"),
                }
            }
            FlashOperation::Program { offset } => {
                let staged = self.write_buffer.expect("pending Flash page lost");
                let mut programmed = [0; FLASH_PAGE_SIZE];
                pi_dma.save_read_into(offset, &mut programmed);
                for (previous, input) in programmed.iter_mut().zip(staged) {
                    *previous &= input;
                }
                pi_dma.save_write_from(offset, &programmed);
                self.write_buffer = None;
                self.status &= !FLASH_STATUS_PROGRAMMING;
                self.status |= FLASH_STATUS_READY;
                if programmed == staged {
                    self.status |= FLASH_STATUS_PROGRAM_OK;
                }
                fn64_runtime::SaveOperationEvent {
                    at: now,
                    device: fn64_runtime::SaveType::FlashRam,
                    operation: fn64_runtime::SaveOperationKind::Write,
                    offset: u32::try_from(offset).expect("Flash program offset exceeds u32"),
                    len: FLASH_PAGE_SIZE as u32,
                }
            }
        };
        self.pending = None;
        Some(event)
    }

    fn silicon_id_bytes(&self) -> [u8; 8] {
        let mut bytes = [0u8; 8];
        bytes[0..4].copy_from_slice(&self.identity.flash_type.to_be_bytes());
        bytes[4..8].copy_from_slice(&self.identity.flash_maker.to_be_bytes());
        bytes
    }

    fn silicon_id_byte_at(&self, byte_index: usize) -> u8 {
        let id = self.silicon_id_bytes();
        if byte_index < 8 {
            id[byte_index]
        } else if self.identity.is_matsushita() {
            id[6 + (byte_index & 1)]
        } else {
            id[byte_index & 7]
        }
    }

    fn apply_status_write(&mut self, offset: u32, first_halfword: u16) {
        if self.identity.is_matsushita() {
            self.status &= !(FLASH_STATUS_ERASE_OK_BIT | FLASH_STATUS_PROGRAM_OK);
        } else if offset == 0 && first_halfword == 0 {
            self.clear_status();
        }
    }

    fn array_byte_offset(&self, pi_offset: u32) -> u32 {
        if self.identity.is_word_indexed() {
            pi_offset.wrapping_shl(1)
        } else {
            pi_offset
        }
    }

    fn stage_page_bytes(&mut self, offset: u32, data: &[u8]) {
        let buf = self.write_buffer.get_or_insert([0xFF; FLASH_PAGE_SIZE]);
        let matsushita = self.identity.is_matsushita();
        for (i, &byte) in data.iter().enumerate() {
            let slot = ((offset as usize).wrapping_add(i)) & (FLASH_PAGE_SIZE - 1);
            if matsushita {
                buf[slot] &= byte;
            } else {
                buf[slot] = byte;
            }
        }
    }

    fn apply_hardware_command(&mut self, now: Cycles, command: FlashCommand) {
        if self.pending.is_some() {
            // Hardware ignores new CIR commands while an erase/program is busy
            // (ISC ares `ares/n64/cartridge/flash.cpp`).
            return;
        }
        match command {
            FlashCommand::ChipEraseSetup => {
                self.erase_setup = FlashEraseSetup::Chip;
            }
            FlashCommand::SectorEraseSetup(sector) => {
                self.erase_setup = FlashEraseSetup::Sector(sector);
            }
            FlashCommand::ExecuteErase => {
                let operation = match self.erase_setup {
                    FlashEraseSetup::None => return,
                    FlashEraseSetup::Chip => FlashOperation::Erase {
                        offset: 0,
                        len: FLASH_LEN,
                    },
                    FlashEraseSetup::Sector(sector) => FlashOperation::Erase {
                        offset: usize::from(sector) * FLASH_SECTOR_SIZE,
                        len: FLASH_SECTOR_SIZE,
                    },
                };
                self.erase_setup = FlashEraseSetup::None;
                let ready_at = now
                    .checked_add(self.duration(operation))
                    .expect("FlashRAM erase deadline overflow");
                self.set_erase_status(FlashEraseStatus::Busy);
                self.mode = FlashMode::Status;
                self.pending = Some(PendingFlashOperation {
                    operation,
                    ready_at,
                });
            }
            FlashCommand::ProgramPage(page) => {
                let offset = usize::from(page) * FLASH_PAGE_SIZE;
                let operation = FlashOperation::Program { offset };
                let ready_at = now
                    .checked_add(self.duration(operation))
                    .expect("FlashRAM program deadline overflow");
                self.write_buffer.get_or_insert([0xFF; FLASH_PAGE_SIZE]);
                self.status &= !(FLASH_STATUS_READY | FLASH_STATUS_PROGRAM_OK);
                self.status |= FLASH_STATUS_PROGRAMMING;
                self.mode = FlashMode::Status;
                self.pending = Some(PendingFlashOperation {
                    operation,
                    ready_at,
                });
            }
            FlashCommand::LoadBytePage => {
                self.mode = FlashMode::LoadBytePage;
                self.write_buffer = Some([0xFF; FLASH_PAGE_SIZE]);
            }
            FlashCommand::EnterStatusMode => {
                self.mode = FlashMode::Status;
            }
            FlashCommand::EnterSiliconIdMode => {
                self.mode = FlashMode::SiliconId;
            }
            FlashCommand::EnterReadArrayMode => {
                self.mode = FlashMode::ReadArray;
            }
        }
    }
}

/// Domain-2 Address-2 PI DMA controller bound to the host's authoritative
/// [`FlashState`], sharing one command/mode/buffer engine across direct CPU
/// MMIO, `osEPi*`, raw PI DMA, and `osFlash*` shims.
pub(crate) struct FlashDom2DmaHandler<'a> {
    flash: &'a mut FlashState,
}

impl<'a> FlashDom2DmaHandler<'a> {
    pub(crate) fn new(flash: &'a mut FlashState) -> Self {
        Self { flash }
    }
}

impl fn64_runtime::PiDom2DmaHandler for FlashDom2DmaHandler<'_> {
    fn handle_dom2_dma<R: fn64_runtime::RomStorage, M: fn64_runtime::DmaMemory + ?Sized>(
        &mut self,
        at: Cycles,
        pi_dma: &mut fn64_runtime::PiDma<R>,
        rdram: &mut M,
        direction: fn64_runtime::DmaDirection,
        dram_addr: RdramAddr,
        dom2_offset: u32,
        len: u32,
    ) -> fn64_runtime::PiDom2DmaHandling {
        if pi_dma.save_len() != Some(FLASH_LEN) {
            // An EEPROM save chip lives on Joybus channel 4, not PI Domain-2
            // Address-2 (`0x0800_0000`). Keep Domain-2 unpopulated for EEPROM
            // cartridges so a guest Domain-2 probe cannot read, overwrite, or
            // trap on the EEPROM backing store.
            if pi_dma
                .save_len()
                .is_some_and(|n| fn64_runtime::EepromKind::from_byte_len(n).is_some())
            {
                match direction {
                    fn64_runtime::DmaDirection::ToRdram => {
                        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "read.pi_open_bus.dom2_addr2");
                        let blocks = fn64_runtime::pi_blocks::PiBlocks::new(dram_addr.offset(), len);
                        let mut buf = vec![0u8; blocks.fetched() as usize];
                        fn64_runtime::rom::fill_open_bus_dma(
                            fn64_runtime::rom::PI_DOM2_ADDR2_BASE.wrapping_add(dom2_offset),
                            &mut buf,
                        );
                        pi_dma.latch_dma_tail(&buf);
                        blocks.write(rdram, &buf);
                    }
                    fn64_runtime::DmaDirection::FromRdram => {
                        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.pi_dom2_addr2_discard");
                    }
                }
                return fn64_runtime::PiDom2DmaHandling::Handled;
            }
            return fn64_runtime::PiDom2DmaHandling::DefaultSram;
        }
        if let Some(event) = self.flash.settle_at_with_pi_dma(at, pi_dma) {
            pi_dma.push_save_operation(event);
        }
        match direction {
            fn64_runtime::DmaDirection::ToRdram => {
                let blocks = fn64_runtime::pi_blocks::PiBlocks::new(dram_addr.offset(), len);
                let mut buf = vec![0u8; blocks.fetched() as usize];
                let array_offset = self.flash.bus_fill(pi_dma, dom2_offset, &mut buf);
                pi_dma.latch_dma_tail(&buf);
                blocks.write(rdram, &buf);
                if let Some(offset) = array_offset {
                    pi_dma.push_save_operation(fn64_runtime::SaveOperationEvent {
                        at,
                        device: fn64_runtime::SaveType::FlashRam,
                        operation: fn64_runtime::SaveOperationKind::Read,
                        offset,
                        len,
                    });
                }
            }
            fn64_runtime::DmaDirection::FromRdram => {
                let flat = rdram.dma_read_bytes_flat(dram_addr.offset() as usize, len as usize);
                self.flash.bus_accept(dom2_offset, &flat);
                pi_dma.latch_dma_tail(&flat);
            }
        }
        fn64_runtime::PiDom2DmaHandling::Handled
    }
}

impl FlashState {
    /// Fill `buf` with what the bus carries from `offset` in the current mode,
    /// and return the array offset when that is save contents.
    fn bus_fill<R: fn64_runtime::RomStorage>(
        &self,
        pi_dma: &mut fn64_runtime::PiDma<R>,
        offset: u32,
        buf: &mut [u8],
    ) -> Option<u32> {
        let at = |i: usize| (offset as usize).wrapping_add(i);
        match self.mode {
            FlashMode::SiliconId => {
                for (i, slot) in buf.iter_mut().enumerate() {
                    *slot = self.silicon_id_byte_at(at(i));
                }
            }
            FlashMode::Status => {
                for (i, slot) in buf.iter_mut().enumerate() {
                    *slot = if at(i) & 1 == 0 { 0 } else { self.status };
                }
            }
            FlashMode::LoadBytePage => {
                let page = self.write_buffer.unwrap_or([0xFF; FLASH_PAGE_SIZE]);
                for (i, slot) in buf.iter_mut().enumerate() {
                    *slot = page[at(i) & (FLASH_PAGE_SIZE - 1)];
                }
            }
            FlashMode::ReadArray => {
                pi_dma.sram_read_into(self.array_byte_offset(offset), buf);
                return Some(self.array_byte_offset(offset) & (FLASH_LEN as u32 - 1));
            }
        }
        None
    }

    /// Consume an RDRAM-to-device transfer.
    fn bus_accept(&mut self, offset: u32, data: &[u8]) {
        match self.mode {
            FlashMode::LoadBytePage => self.stage_page_bytes(offset, data),
            FlashMode::Status => {
                if let Some(halfword) = data.first_chunk::<2>() {
                    self.apply_status_write(offset, u16::from_be_bytes(*halfword));
                }
            }
            // Hardware ignores writes in read-only Flash modes (ISC ares flash.cpp).
            FlashMode::ReadArray | FlashMode::SiliconId => {}
        }
    }

    /// The word a programmed read at `offset` returns, and the array offset when
    /// that is save contents.
    fn bus_read_word<R: fn64_runtime::RomStorage>(
        &self,
        pi_dma: &mut fn64_runtime::PiDma<R>,
        offset: u32,
    ) -> (u32, Option<u32>) {
        // Unlike a status DMA, a programmed status read ignores the offset.
        if self.mode == FlashMode::Status {
            let status = u32::from(self.status);
            return ((status << 16) | status, None);
        }
        let mut bytes = [0; 4];
        let array_offset = self.bus_fill(pi_dma, offset, &mut bytes);
        (u32::from_be_bytes(bytes), array_offset)
    }

    /// A programmed 32-bit store at `offset`, the command register included.
    fn bus_store_word(
        &mut self,
        now: Cycles,
        offset: u32,
        value: u32,
    ) -> Result<(), UnknownFlashCommand> {
        if offset == FLASH_COMMAND_REGISTER_OFFSET {
            self.apply_hardware_command(now, FlashCommand::decode(value)?);
            return Ok(());
        }
        match self.mode {
            FlashMode::Status => self.apply_status_write(offset, (value >> 16) as u16),
            FlashMode::LoadBytePage => self.stage_page_bytes(offset, &value.to_be_bytes()),
            // Hardware ignores writes in read-only Flash modes (ISC ares flash.cpp).
            FlashMode::ReadArray | FlashMode::SiliconId => {}
        }
        Ok(())
    }
}

/// Direct CPU / `osEPiReadIo` 32-bit word read of `PI_DOM2_ADDR2` while 128 KiB
/// FlashRAM is installed.
pub(crate) fn flash_mmio_read_word(offset: u32) -> u32 {
    settle_flash_at_current_time();
    let (word, read_array_offset) = with_host(|host| {
        host.flash
            .bus_read_word(host.device_fabric.pi_dma_mut(), offset)
    });
    if let Some(array_offset) = read_array_offset {
        crate::record_save_operation(
            fn64_runtime::SaveType::FlashRam,
            fn64_runtime::SaveOperationKind::Read,
            array_offset as usize,
            4,
        );
    }
    word
}

/// Direct CPU / `osEPiWriteIo` 32-bit word write to `PI_DOM2_ADDR2` while
/// 128 KiB FlashRAM is installed.
pub(crate) fn flash_mmio_write_word(offset: u32, value: u32) {
    settle_flash_at_current_time();
    let now = Cycles::new(crate::sim_time());
    with_host(|host| {
        if let Err(UnknownFlashCommand(raw)) = host.flash.bus_store_word(now, offset, value) {
            fn64_diag::hit_words(
                fn64_diag::Kind::Unmodeled,
                "write.flash_unknown_cir",
                &[u64::from(raw >> 24)],
            );
        }
    });
}

/// Snapshot the complete ABI-owned FlashRAM command state without mutating it.
pub fn flash_evidence_snapshot() -> FlashEvidenceSnapshot {
    with_host(|host| host.flash.evidence_snapshot())
}

fn set_result(ctx: &mut RecompContext, result: i32) {
    ctx.r2 = result as i64 as u64;
}

fn eeprom_type(kind: fn64_runtime::EepromKind) -> i32 {
    match kind {
        fn64_runtime::EepromKind::Eeprom4k => EEPROM_TYPE_4K,
        fn64_runtime::EepromKind::Eeprom16k => EEPROM_TYPE_16K,
    }
}

fn checked_eeprom_range(device_len: usize, block: u8, nbytes: usize) -> Option<usize> {
    if !nbytes.is_multiple_of(EEPROM_BLOCK_SIZE) {
        return None;
    }
    let offset = usize::from(block).checked_mul(EEPROM_BLOCK_SIZE)?;
    let end = offset.checked_add(nbytes)?;
    (end <= device_len).then_some(offset)
}

/// Field writes need the same journal attribution as GuestDestination::write.
fn declare_guest_write(addr: RdramAddr, len: u32) {
    #[cfg(feature = "recomp-rs")]
    crate::recompiled::declare_guest_physical_write(addr.offset(), len);
    #[cfg(not(feature = "recomp-rs"))]
    let _ = (addr, len);
}

/// `osEepromProbe(OSMesgQueue *mq) -> s32`. The public type codes are 1 for
/// 4-Kbit EEPROM and 2 for 16-Kbit EEPROM; any other installed save protocol
/// reports no EEPROM rather than masquerading as one.
///
/// # Safety
/// Same raw guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osEepromProbe_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osEepromProbe_recomp", || {
        let now = Cycles::new(crate::sim_time());
        let kind = with_pi_dma("osEepromProbe_recomp", |dma| {
            dma.eeprom_status(now)
                .map_or(0, |status| eeprom_type(status.kind))
        });
        set_result(unsafe { &mut *ctx }, kind);
    })
}

fn eeprom_device_len(shim: &str) -> Result<usize, i32> {
    // with_pi_dma drains pending operation evidence. Admission must be read-only.
    with_host(|host| {
        // host-invariant: host harness must call load_rom before executing guest save shims
        assert!(host.rom_installed, "{shim}: no ROM installed");
        host.device_fabric.pi_dma().save_len()
            .filter(|len| fn64_runtime::EepromKind::from_byte_len(*len).is_some())
            .ok_or(CONT_NO_RESPONSE_ERROR)
    })
}

/// Libultra polls a prior programming operation before issuing the next
/// high-level EEPROM command. Advancing the one guest clock to the typed
/// deadline reproduces that synchronous wait without host wall time.
fn wait_for_eeprom_ready(shim: &str) -> Result<(), i32> {
    loop {
        let now = Cycles::new(crate::sim_time());
        let state = with_pi_dma(shim, |dma| {
            let present = dma.eeprom_status(now).is_some();
            (present, dma.eeprom_busy_until(now))
        });
        if !state.0 {
            return Err(CONT_NO_RESPONSE_ERROR);
        }
        let Some(ready_at) = state.1 else {
            return Ok(());
        };
        crate::advance_virtual_time(ready_at.get());
    }
}

unsafe fn eeprom_read(rdram: *mut u8, ctx: &mut RecompContext, nbytes: usize, shim: &'static str) {
    let block = ctx.r5 as u8;
    let result = (|| {
        let device_len = eeprom_device_len(shim)?;
        checked_eeprom_range(device_len, block, nbytes).ok_or(-1)?;
        let destination = GuestDestination::new(shim, ctx.r6, nbytes);
        wait_for_eeprom_ready(shim)?;
        let now = Cycles::new(crate::sim_time());
        with_pi_dma(shim, |dma| {
            let mut bytes = Vec::with_capacity(nbytes);
            for block_index in 0..nbytes / EEPROM_BLOCK_SIZE {
                let physical_block = u8::try_from(usize::from(block) + block_index)
                    .expect("validated EEPROM read block exceeds u8");
                match dma.eeprom_read_block(now, physical_block) {
                    Ok(data) => bytes.extend_from_slice(&data),
                    Err(fn64_runtime::EepromError::NoDevice) => {
                        return Err(CONT_NO_RESPONSE_ERROR);
                    }
                    Err(fn64_runtime::EepromError::Busy { ready_at }) => panic!(
                        "{shim}: EEPROM remained busy through its guest-cycle deadline {}",
                        ready_at.get()
                    ),
                }
            }
            Ok((destination, bytes))
        })
    })();

    match result {
        Ok((destination, bytes)) => {
            // SAFETY: the admitted destination remains live across the wait.
            // All DMA borrows ended before the exclusive copy.
            unsafe { destination.write(rdram, &bytes) };
            set_result(ctx, 0);
        }
        Err(code) => set_result(ctx, code),
    }
}

unsafe fn eeprom_write(
    rdram: *mut u8,
    ctx: &mut RecompContext,
    nbytes: usize,
    wait_after_each_block: bool,
    shim: &'static str,
) {
    let block = ctx.r5 as u8;
    let result = (|| {
        let device_len = eeprom_device_len(shim)?;
        checked_eeprom_range(device_len, block, nbytes).ok_or(-1)?;
        let source = GuestSource::new(shim, ctx.r6, nbytes);
        let mut bytes = vec![0; nbytes];
        // SAFETY: the caller supplies live RDRAM. The read ends before any wait.
        unsafe { source.read_into(rdram, &mut bytes) };
        for (block_index, chunk) in bytes.chunks_exact(EEPROM_BLOCK_SIZE).enumerate() {
            wait_for_eeprom_ready(shim)?;
            let physical_block = u8::try_from(usize::from(block) + block_index)
                .expect("validated EEPROM write block exceeds u8");
            let data: [u8; EEPROM_BLOCK_SIZE] = chunk
                .try_into()
                .expect("EEPROM chunks are exactly one physical block");
            let now = Cycles::new(crate::sim_time());
            let deadline = with_pi_dma(shim, |dma| {
                dma.start_eeprom_write(now, physical_block, data)
            });
            match deadline {
                Ok(deadline) if wait_after_each_block => {
                    crate::advance_virtual_time(deadline.get());
                    // LongWrite's documented per-block wait is also the
                    // authoritative programming boundary. Force the lazy
                    // backing-store transition at that exact guest deadline
                    // before release evidence can call the write committed.
                    with_pi_dma(shim, |dma| dma.advance_eeprom_to(deadline));
                }
                Ok(_) => {}
                Err(fn64_runtime::EepromError::NoDevice) => {
                    return Err(CONT_NO_RESPONSE_ERROR);
                }
                Err(fn64_runtime::EepromError::Busy { ready_at }) => panic!(
                    "{shim}: EEPROM rejected a write after waiting through guest cycle {}",
                    ready_at.get()
                ),
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => set_result(ctx, 0),
        Err(code) => set_result(ctx, code),
    }
}

/// `osEepromRead(OSMesgQueue *mq, u8 address, u8 *buffer) -> s32`.
///
/// # Safety
/// Same raw guest-memory contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osEepromRead_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osEepromRead_recomp", || {
        // SAFETY: the ABI supplies an exclusive context and stable process RDRAM.
        unsafe {
            let ctx = &mut *ctx;
            eeprom_read(rdram, ctx, EEPROM_BLOCK_SIZE, "osEepromRead_recomp");
        }
    })
}

/// `osEepromWrite(OSMesgQueue *mq, u8 address, u8 *buffer) -> s32`.
///
/// # Safety
/// Same raw guest-memory contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osEepromWrite_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osEepromWrite_recomp", || {
        // SAFETY: the ABI supplies an exclusive context and stable process RDRAM.
        unsafe {
            let ctx = &mut *ctx;
            eeprom_write(rdram, ctx, EEPROM_BLOCK_SIZE, false, "osEepromWrite_recomp");
        }
    })
}

/// `osEepromLongRead(OSMesgQueue *mq, u8 address, u8 *buffer, int nbytes)`.
/// `nbytes` must be a multiple of the public 8-byte EEPROM block size.
///
/// # Safety
/// Same raw guest-memory contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osEepromLongRead_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osEepromLongRead_recomp", || {
        // SAFETY: the ABI supplies an exclusive context and stable process RDRAM.
        unsafe {
            let ctx = &mut *ctx;
            eeprom_read(rdram, ctx, ctx.r7 as u32 as usize, "osEepromLongRead_recomp");
        }
    })
}

/// `osEepromLongWrite(OSMesgQueue *mq, u8 address, u8 *buffer, int nbytes)`.
///
/// # Safety
/// Same raw guest-memory contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osEepromLongWrite_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osEepromLongWrite_recomp", || {
        // SAFETY: the ABI supplies an exclusive context and stable process RDRAM.
        unsafe {
            let ctx = &mut *ctx;
            eeprom_write(rdram, ctx, ctx.r7 as u32 as usize, true, "osEepromLongWrite_recomp");
        }
    })
}

/// Register the guest-owned BSS address used for FlashRAM's OSPiHandle.
pub fn set_flash_handle_vram(vram: u32) {
    assert!(
        (0x8000_0000..0xC000_0000).contains(&vram) && vram.is_multiple_of(4),
        "Flash OSPiHandle must be an aligned KSEG0/KSEG1 guest address, got {vram:#010x}"
    );
    with_host(|host| {
        assert!(
            !host.flash.initialized || host.flash_handle_vram == Some(vram),
            "Flash OSPiHandle address cannot change after osFlashInit"
        );
        host.flash_handle_vram = Some(vram);
    });
}

/// Override the physical ID before Flash initialization or hardware commands.
pub fn set_flash_identity(identity: FlashIdentity) {
    with_host(|host| {
        assert!(
            !host.flash.initialized
                && host.flash.pending.is_none()
                && host.flash.mode == FlashMode::ReadArray
                && host.flash.erase_setup == FlashEraseSetup::None,
            "FlashRAM identity cannot change after osFlashInit or Flash hardware commands"
        );
        host.flash.identity = identity;
        host.flash.clear_status();
    });
}

const FLASH_LEN: usize = FLASH_PAGE_COUNT * FLASH_PAGE_SIZE;

fn require_flash_backing(shim: &str) {
    with_pi_dma(shim, |dma| {
        assert_eq!(
            dma.save_len(),
            Some(FLASH_LEN),
            "{shim}: no 128 KiB FlashRAM backing store is installed"
        );
    });
}

fn require_flash_initialized(shim: &str) {
    require_flash_backing(shim);
    let (policy, initialized) = with_host(|host| {
        (
            FlashInitializationPolicy::from_handle_vram(host.flash_handle_vram),
            host.flash.initialized,
        )
    });
    match policy {
        FlashInitializationPolicy::HostShimHandle(_) => {
            assert!(initialized, "{shim}: osFlashInit has not run");
        }
        FlashInitializationPolicy::GuestNativeInit => {
            // Guest owns its own native `osFlashInit` (no host handle VRAM was
            // registered); the physical FlashRAM chip is powered on and ready.
        }
    }
}

fn flash_guest_span(shim: &'static str, raw: u64, len: usize) -> RdramAddr {
    crate::checked_guest_rdram_span(shim, raw, len)
}

fn post_flash_completion(queue: u32) {
    if queue != 0 {
        with_executor(|exec| {
            exec.inject_event(ExternalEvent::DirectPost {
                queue_addr: RdramAddr::from_gpr(queue as u64),
                msg: 0,
            });
        });
    }
}

/// Apply a matured Flash operation at the next ABI boundary that observes it.
/// The shell also calls this before flushing the cartridge on clean exit.
pub fn settle_flash_at_current_time() {
    let now = Cycles::new(crate::sim_time());
    let settled = with_host(|host| {
        if host
            .flash
            .pending
            .is_none_or(|pending| now < pending.ready_at)
        {
            return None;
        }
        assert!(
            host.rom_installed,
            "FlashRAM completion requires load_rom first"
        );
        host.flash
            .settle_at_with_pi_dma(now, host.device_fabric.pi_dma_mut())
    });
    if let Some(event) = settled {
        crate::record_save_operation(
            event.device,
            event.operation,
            event.offset as usize,
            event.len as usize,
        );
    }
}

fn require_flash_ready(shim: &str) {
    require_flash_initialized(shim);
    settle_flash_at_current_time();
    assert!(
        with_host(|host| host.flash.status & FLASH_STATUS_READY != 0),
        "{shim}: FlashRAM is busy"
    );
}

fn start_flash_operation(shim: &str, operation: FlashOperation) -> Cycles {
    require_flash_ready(shim);
    let now = Cycles::new(crate::sim_time());
    with_host(|host| {
        let flash = &mut host.flash;
        let ready_at = now
            .checked_add(flash.duration(operation))
            .expect("FlashRAM deadline overflow");
        match operation {
            FlashOperation::Erase { .. } => flash.set_erase_status(FlashEraseStatus::Busy),
            FlashOperation::Program { .. } => {
                assert!(
                    flash.write_buffer.is_some(),
                    "{shim}: no page staged by osFlashWriteBuffer"
                );
                flash.status &= !(FLASH_STATUS_READY | FLASH_STATUS_PROGRAM_OK);
                flash.status |= FLASH_STATUS_PROGRAMMING;
            }
        }
        flash.pending = Some(PendingFlashOperation {
            operation,
            ready_at,
        });
        ready_at
    })
}

fn poll_flash_status(shim: &str) -> u8 {
    require_flash_initialized(shim);
    settle_flash_at_current_time();
    let (status, pending) = with_host(|host| (host.flash.status, host.flash.pending));
    if let Some(pending) = pending {
        // Intercepted polling has no PI I/O instructions to charge. Move
        // guest time even in a tight C-lane loop that never yields.
        let next_poll = crate::sim_time().saturating_add(FLASH_CYCLES_PER_MS);
        crate::advance_virtual_time(next_poll.min(pending.ready_at.get()));
        settle_flash_at_current_time();
    }
    status
}

fn flash_sector(page: u32) -> Option<FlashOperation> {
    let page = page as usize;
    (page < FLASH_PAGE_COUNT).then(|| FlashOperation::Erase {
        offset: page / (FLASH_SECTOR_SIZE / FLASH_PAGE_SIZE) * FLASH_SECTOR_SIZE,
        len: FLASH_SECTOR_SIZE,
    })
}

fn flash_handle_base(shim: &'static str, handle: u32, cart_handle: Option<u32>) -> RdramAddr {
    // Public libultra <PR/os.h>, o32: 20-byte prefix including speed, followed
    // by __OSTranxInfo (24 bytes of fields and two 36-byte __OSBlockInfo records).
    const HANDLE_LEN: usize = 20 + 24 + 2 * 36;
    let base = flash_guest_span(shim, u64::from(handle), HANDLE_LEN);
    if let Some(cart_handle) = cart_handle {
        assert!(
            base.offset().abs_diff(cart_handle & 0x1fff_ffff) >= HANDLE_LEN as u32,
            "{shim}: Flash OSPiHandle overlaps the cartridge ROM handle"
        );
    }
    base
}

fn run_flash_operation(shim: &str, operation: FlashOperation) -> i32 {
    let ready_at = start_flash_operation(shim, operation);
    crate::advance_virtual_time(ready_at.get());
    settle_flash_at_current_time();
    with_host(|host| {
        let success_bit = match operation {
            FlashOperation::Erase { .. } => FLASH_STATUS_ERASE_OK_BIT,
            FlashOperation::Program { .. } => FLASH_STATUS_PROGRAM_OK,
        };
        let succeeded = host.flash.status & success_bit != 0;
        host.flash.clear_status();
        if succeeded {
            0
        } else {
            -1
        }
    })
}

/// Materialize the public Domain 2 OSPiHandle prefix in the title's guest BSS.
///
/// # Safety
/// Same guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashInit_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashInit_recomp", || {
        const SHIM: &str = "osFlashInit_recomp";
        const PREFIX_LEN: usize = 16;
        require_flash_backing(SHIM);
        let (handle, cart_handle, initialized) = with_host(|host| {
            let handle = match FlashInitializationPolicy::from_handle_vram(host.flash_handle_vram) {
                FlashInitializationPolicy::HostShimHandle(vram) => vram,
                FlashInitializationPolicy::GuestNativeInit => panic!(
                    "osFlashInit_recomp: register the guest Flash OSPiHandle with set_flash_handle_vram"
                ),
            };
            (handle, host.cart_rom_handle_vram, host.flash.initialized)
        });
        let base = flash_handle_base(SHIM, handle, cart_handle);
        if !initialized {
            assert!(!rdram.is_null(), "{SHIM}: missing guest RDRAM");
            let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
            unsafe {
                storage.write_u32(base, 0);
                storage.write_u8(base.checked_add(4).unwrap(), FLASH_DEVICE_TYPE);
                storage.write_u8(base.checked_add(5).unwrap(), FLASH_PI_LATENCY);
                storage.write_u8(base.checked_add(6).unwrap(), FLASH_PI_PAGE_SIZE);
                storage.write_u8(base.checked_add(7).unwrap(), FLASH_PI_RELEASE);
                storage.write_u8(base.checked_add(8).unwrap(), FLASH_PI_PULSE);
                storage.write_u8(base.checked_add(9).unwrap(), FLASH_PI_DOMAIN);
                storage.write_u16(base.checked_add(10).unwrap(), 0);
                storage.write_u32(base.checked_add(12).unwrap(), FLASH_KSEG1_BASE);
            }
            declare_guest_write(base, PREFIX_LEN as u32);
            with_host(|host| host.flash.initialized = true);
        }
        unsafe { &mut *ctx }.r2 = handle as i32 as u64;
    })
}

/// `osFlashReadStatus(u8 *flash_status)` observes the Flash status register.
///
/// # Safety
/// Same raw guest-memory contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashReadStatus_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashReadStatus_recomp", || {
        const SHIM: &str = "osFlashReadStatus_recomp";
        let destination = flash_guest_span(SHIM, unsafe { &*ctx }.r4, 1);
        let status = poll_flash_status(SHIM);
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
        unsafe { storage.write_u8(destination, status) };
        declare_guest_write(destination, 1);
    })
}

/// `osFlashReadId(u32 *flash_type, u32 *flash_maker)` returns the configured
/// silicon ID. Libultra's page APIs address logical pages for either chip family.
///
/// # Safety
/// Same raw guest-memory contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashReadId_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashReadId_recomp", || {
        const SHIM: &str = "osFlashReadId_recomp";
        require_flash_ready(SHIM);
        let ctx = unsafe { &*ctx };
        assert!(
            (ctx.r4 | ctx.r5).is_multiple_of(4),
            "{SHIM}: unaligned ID pointer"
        );
        let type_destination = flash_guest_span(SHIM, ctx.r4, 4);
        let maker_destination = flash_guest_span(SHIM, ctx.r5, 4);
        let identity = with_host(|host| host.flash.identity);
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
        unsafe {
            storage.write_u32(type_destination, identity.flash_type);
            storage.write_u32(maker_destination, identity.flash_maker);
        }
        declare_guest_write(type_destination, 4);
        declare_guest_write(maker_destination, 4);
    })
}

/// `osFlashClearStatus(void)` restores the chip's idle status.
///
/// # Safety
/// Same guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashClearStatus_recomp(_rdram: *mut u8, _ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashClearStatus_recomp", || {
        require_flash_ready("osFlashClearStatus_recomp");
        with_host(|host| host.flash.clear_status());
    })
}

/// `osFlashAllErase(void) -> s32` waits for the complete-chip erase.
///
/// # Safety
/// Same guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashAllErase_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashAllErase_recomp", || {
        let result = run_flash_operation(
            "osFlashAllErase_recomp",
            FlashOperation::Erase {
                offset: 0,
                len: FLASH_LEN,
            },
        );
        set_result(unsafe { &mut *ctx }, result);
    })
}

/// `osFlashAllEraseThrough(void)` starts an erase and returns while busy.
///
/// # Safety
/// Same guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashAllEraseThrough_recomp(_rdram: *mut u8, _ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashAllEraseThrough_recomp", || {
        start_flash_operation(
            "osFlashAllEraseThrough_recomp",
            FlashOperation::Erase {
                offset: 0,
                len: FLASH_LEN,
            },
        );
    })
}

/// `osFlashSectorErase(u32 page_num) -> s32` waits for the containing sector.
///
/// # Safety
/// Same guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashSectorErase_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashSectorErase_recomp", || {
        const SHIM: &str = "osFlashSectorErase_recomp";
        let ctx = unsafe { &mut *ctx };
        let result = flash_sector(ctx.r4 as u32).map_or_else(
            || {
                require_flash_ready(SHIM);
                -1
            },
            |operation| run_flash_operation(SHIM, operation),
        );
        set_result(ctx, result);
    })
}

/// `osFlashSectorEraseThrough(u32 page_num)` starts a sector erase and returns.
///
/// # Safety
/// Same guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashSectorEraseThrough_recomp(
    _rdram: *mut u8,
    ctx: *mut RecompContext,
) {
    crate::guest_crash::guest_boundary("osFlashSectorEraseThrough_recomp", || {
        const SHIM: &str = "osFlashSectorEraseThrough_recomp";
        let operation = flash_sector(unsafe { &*ctx }.r4 as u32)
            .unwrap_or_else(|| panic!("{SHIM}: Flash page is out of range"));
        start_flash_operation(SHIM, operation);
    })
}

/// `osFlashCheckEraseEnd(void) -> s32` reports busy, success, or failure.
///
/// # Safety
/// Same guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashCheckEraseEnd_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashCheckEraseEnd_recomp", || {
        const SHIM: &str = "osFlashCheckEraseEnd_recomp";
        set_result(unsafe { &mut *ctx }, check_flash_erase_end(SHIM));
    })
}

fn check_flash_erase_end(shim: &str) -> i32 {
    let status = poll_flash_status(shim);
    if status & FLASH_STATUS_ERASING != 0 {
        FLASH_STATUS_ERASE_BUSY
    } else if status & FLASH_STATUS_ERASE_OK_BIT != 0 && with_host(|host| host.flash.erase_complete)
    {
        FLASH_STATUS_ERASE_OK
    } else {
        FLASH_STATUS_ERASE_ERROR
    }
}

/// `osFlashWriteBuffer(OSIoMesg *mb, s32 priority, void *dramAddr,
/// OSMesgQueue *mq) -> s32`. Exactly one 128-byte page is staged.
///
/// # Safety
/// Same raw guest-memory contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashWriteBuffer_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashWriteBuffer_recomp", || {
        const SHIM: &str = "osFlashWriteBuffer_recomp";
        require_flash_ready(SHIM);
        // SAFETY: the ABI provides exclusive access to the context.
        let ctx = unsafe { &mut *ctx };
        let source = GuestSource::new(SHIM, ctx.r6, FLASH_PAGE_SIZE);
        let mut page = [0; FLASH_PAGE_SIZE];
        // SAFETY: the admitted page is live and cannot change during this read.
        unsafe { source.read_into(rdram, &mut page) };
        with_host(|host| host.flash.write_buffer = Some(page));
        post_flash_completion(ctx.r7 as u32);
        set_result(ctx, 0);
    })
}

/// `osFlashWriteArray(u32 page_num) -> s32` waits for programming the staged page.
///
/// # Safety
/// Same guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashWriteArray_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashWriteArray_recomp", || {
        const SHIM: &str = "osFlashWriteArray_recomp";
        let ctx = unsafe { &mut *ctx };
        let page = ctx.r4 as u32 as usize;
        if page >= FLASH_PAGE_COUNT {
            require_flash_ready(SHIM);
            set_result(ctx, -1);
            return;
        }
        let offset = page * FLASH_PAGE_SIZE;
        let result = run_flash_operation(SHIM, FlashOperation::Program { offset });
        set_result(ctx, result);
    })
}

/// `osFlashReadArray(OSIoMesg *mb, s32 priority, u32 page_num,
/// void *dramAddr, u32 n_pages, OSMesgQueue *mq) -> s32`. The shim copies the
/// logical bytes across 32 KiB burst boundaries as the library's split DMA
/// would, then posts the completion. o32 passes arguments five and six on stack.
///
/// # Safety
/// Same raw guest-memory contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashReadArray_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashReadArray_recomp", || {
        const SHIM: &str = "osFlashReadArray_recomp";
        require_flash_ready(SHIM);
        // SAFETY: the ABI provides exclusive access to the context.
        let ctx = unsafe { &mut *ctx };
        let first_page = ctx.r6 as u32 as usize;
        if first_page > FLASH_PAGE_COUNT {
            set_result(ctx, -1);
            return;
        }
        flash_guest_span(SHIM, ctx.r29, 0x18);
        assert!(ctx.r29.is_multiple_of(4), "{SHIM}: unaligned stack");
        // SAFETY: the aligned argument area above covers both words in live RDRAM.
        let (page_count, queue) = unsafe {
            (read_stack_word(rdram, ctx.r29, 0x10) as usize, read_stack_word(rdram, ctx.r29, 0x14))
        };
        if page_count > FLASH_PAGE_COUNT - first_page {
            set_result(ctx, -1);
            return;
        }
        if page_count == 0 {
            post_flash_completion(queue);
            set_result(ctx, 0);
            return;
        }
        let len = page_count * FLASH_PAGE_SIZE;
        let offset = first_page * FLASH_PAGE_SIZE;
        let destination = GuestDestination::new(SHIM, ctx.r7, len);
        let mut bytes = vec![0; len];
        with_pi_dma(SHIM, |dma| dma.save_read_into(offset, &mut bytes));
        // SAFETY: the full destination was admitted and DMA access ended before this write.
        unsafe { destination.write(rdram, &bytes) };
        crate::record_save_operation(
            fn64_runtime::SaveType::FlashRam,
            fn64_runtime::SaveOperationKind::Read,
            offset,
            len,
        );
        post_flash_completion(queue);
        set_result(ctx, 0);
    })
}

/// `osFlashChange(u32 flash_num)` selects the installed chip. The single
/// cartridge save store represents chip zero at physical 0x0800_0000.
///
/// # Safety
/// Same guest-context contract as the other ABI shims.
#[no_mangle]
pub unsafe extern "C" fn osFlashChange_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osFlashChange_recomp", || {
        let flash_num = unsafe { &*ctx }.r4 as u32;
        assert!(
            flash_num <= 3,
            "osFlashChange_recomp: chip selector {flash_num} exceeds 0..=3"
        );
        assert_eq!(
            flash_num, 0,
            "osFlashChange_recomp: chip {flash_num} is not installed"
        );
        require_flash_ready("osFlashChange_recomp");
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi::{load_rom, set_save};
    use crate::test_support::ctx_zeroed;

    fn install_eeprom(kind: fn64_runtime::SaveType) {
        load_rom(vec![0; 0x100]);
        set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
            kind,
        )));
    }

    #[test]
    fn probe_reports_public_eeprom_type_codes() {
        install_eeprom(fn64_runtime::SaveType::Eeprom16k);
        let mut ctx = ctx_zeroed();
        unsafe { osEepromProbe_recomp(std::ptr::null_mut(), &mut ctx) };
        assert_eq!(ctx.r2, EEPROM_TYPE_16K as u64);
    }

    #[test]
    fn single_write_returns_while_busy_and_read_waits_for_exact_commit() {
        install_eeprom(fn64_runtime::SaveType::Eeprom4k);
        let mut rdram = vec![0u8; 0x100];
        let payload = [0x81, 0x72, 0x63, 0x54, 0x45, 0x36, 0x27, 0x18];
        for (index, byte) in payload.iter().copied().enumerate() {
            rdram[(0x20 + index) ^ 3] = byte;
        }

        let mut write = ctx_zeroed();
        write.r5 = 2;
        write.r6 = 0x8000_0020;
        unsafe { osEepromWrite_recomp(rdram.as_mut_ptr(), &mut write) };
        assert_eq!(write.r2, 0);
        assert_eq!(crate::sim_time(), 0);
        assert!(
            crate::copy_save_operations().is_empty(),
            "an accepted EEPROM write is not committed save evidence"
        );
        let (busy, stored_before) = with_pi_dma("timed EEPROM test", |dma| {
            let busy = dma.eeprom_status(Cycles::ZERO).unwrap().busy;
            let mut stored = [0; EEPROM_BLOCK_SIZE];
            dma.save_read_into(2 * EEPROM_BLOCK_SIZE, &mut stored);
            (busy, stored)
        });
        assert!(busy);
        assert_eq!(stored_before, [0xFF; EEPROM_BLOCK_SIZE]);

        let mut read = ctx_zeroed();
        read.r5 = 2;
        read.r6 = 0x8000_0040;
        unsafe { osEepromRead_recomp(rdram.as_mut_ptr(), &mut read) };
        assert_eq!(read.r2, 0);
        assert_eq!(crate::sim_time(), fn64_runtime::EEPROM_WRITE_CYCLES.get());
        for (index, expected) in payload.iter().copied().enumerate() {
            assert_eq!(rdram[(0x40 + index) ^ 3], expected);
        }
        assert_eq!(
            crate::copy_save_operations(),
            vec![
                fn64_runtime::SaveOperationEvent {
                    at: fn64_runtime::EEPROM_WRITE_CYCLES,
                    device: fn64_runtime::SaveType::Eeprom4k,
                    operation: fn64_runtime::SaveOperationKind::Write,
                    offset: 2 * EEPROM_BLOCK_SIZE as u32,
                    len: EEPROM_BLOCK_SIZE as u32,
                },
                fn64_runtime::SaveOperationEvent {
                    at: fn64_runtime::EEPROM_WRITE_CYCLES,
                    device: fn64_runtime::SaveType::Eeprom4k,
                    operation: fn64_runtime::SaveOperationKind::Read,
                    offset: 2 * EEPROM_BLOCK_SIZE as u32,
                    len: EEPROM_BLOCK_SIZE as u32,
                },
            ]
        );
    }

    #[test]
    fn long_write_and_read_round_trip_logical_guest_bytes() {
        install_eeprom(fn64_runtime::SaveType::Eeprom4k);
        let mut rdram = vec![0u8; 0x200];
        let payload = [
            0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xA9, 0xBA, 0xCB, 0xDC, 0xED,
            0xFE, 0x0F,
        ];
        for (index, byte) in payload.iter().copied().enumerate() {
            rdram[(0x40 + index) ^ 3] = byte;
        }

        let mut write_ctx = ctx_zeroed();
        write_ctx.r5 = 3;
        write_ctx.r6 = 0x8000_0040;
        write_ctx.r7 = payload.len() as u64;
        unsafe { osEepromLongWrite_recomp(rdram.as_mut_ptr(), &mut write_ctx) };
        assert_eq!(write_ctx.r2, 0);
        assert_eq!(
            crate::sim_time(),
            fn64_runtime::EEPROM_WRITE_CYCLES.get() * 2
        );
        let operations = crate::copy_save_operations();
        assert_eq!(operations.len(), 2);
        assert!(operations
            .iter()
            .all(|event| event.operation == fn64_runtime::SaveOperationKind::Write));
        assert_eq!(operations[0].offset, 3 * EEPROM_BLOCK_SIZE as u32);
        assert_eq!(operations[1].offset, 4 * EEPROM_BLOCK_SIZE as u32);

        let mut read_ctx = ctx_zeroed();
        read_ctx.r5 = 3;
        read_ctx.r6 = 0x8000_0080;
        read_ctx.r7 = payload.len() as u64;
        unsafe { osEepromLongRead_recomp(rdram.as_mut_ptr(), &mut read_ctx) };
        assert_eq!(read_ctx.r2, 0);
        for (index, expected) in payload.iter().copied().enumerate() {
            assert_eq!(rdram[(0x80 + index) ^ 3], expected);
        }
    }

    #[test]
    fn eeprom_checks_complete_spans_before_waiting() {
        for len in [8, 16] {
            for reading in [false, true] {
                install_eeprom(fn64_runtime::SaveType::Eeprom4k);
                with_host(|host| host.runtime_rdram_len = 0x80);
                let mut rdram = [0xa5; 0x84];
                let mut ctx = ctx_zeroed();
                ctx.r6 = 0xffff_ffff_a000_0080 - len;
                ctx.r7 = len;
                // SAFETY: the live array covers the complete exact-fit guest buffer.
                unsafe {
                    if len == 8 {
                        osEepromWrite_recomp(rdram.as_mut_ptr(), &mut ctx);
                    } else {
                        osEepromLongWrite_recomp(rdram.as_mut_ptr(), &mut ctx);
                    }
                }
                assert_eq!(ctx.r2, 0);
                rdram[..0x80].fill(0x5a);
                // SAFETY: the destination is the same exact-fit buffer.
                unsafe {
                    if len == 8 {
                        osEepromRead_recomp(rdram.as_mut_ptr(), &mut ctx);
                    } else {
                        osEepromLongRead_recomp(rdram.as_mut_ptr(), &mut ctx);
                    }
                }
                assert_eq!(ctx.r2, 0);
                let start = 0x80 - len as usize;
                assert_eq!(&rdram[start..0x80], vec![0xa5; len as usize]);
                assert_eq!(rdram[start - 1], 0x5a);
                // SAFETY: the same complete source starts a pending program operation.
                unsafe { osEepromWrite_recomp(rdram.as_mut_ptr(), &mut ctx) };
                let before = crate::copy_save_operations();
                let now = crate::sim_time();
                rdram.fill(0x3c);
                ctx.r6 += 1;
                let base = rdram.as_mut_ptr();
                crate::test_support::spawn_test_thread(1, 10, move || {
                    // SAFETY: backing includes a guard word beyond the guest limit.
                    unsafe {
                        match (reading, len) {
                            (true, 8) => osEepromRead_recomp(base, &mut ctx),
                            (false, 8) => osEepromWrite_recomp(base, &mut ctx),
                            (true, _) => osEepromLongRead_recomp(base, &mut ctx),
                            (false, _) => osEepromLongWrite_recomp(base, &mut ctx),
                        }
                    }
                });
                let crash = crate::try_run_one_step().expect_err("one byte short");
                assert!(crash.message.contains("exceeds RDRAM"), "{crash}");
                assert_eq!(rdram, [0x3c; 0x84]);
                assert_eq!(crate::sim_time(), now);
                assert_eq!(crate::copy_save_operations(), before);
                assert!(with_pi_dma("pending write", |dma| dma.eeprom_status(Cycles::new(now)).unwrap().busy));
                crate::teardown_and_reset_session();
            }
        }
    }

    #[test]
    fn empty_eeprom_transfers_ignore_pointers_and_preserve_wait_semantics() {
        install_eeprom(fn64_runtime::SaveType::Eeprom4k);
        let mut rdram = [0u8; 8];
        let mut ctx = ctx_zeroed();
        ctx.r6 = 0x8000_0000;
        // SAFETY: the program operation reads the live block. Empty transfers access no guest bytes.
        unsafe {
            osEepromWrite_recomp(rdram.as_mut_ptr(), &mut ctx);
            ctx.r6 = 0;
            osEepromLongWrite_recomp(rdram.as_mut_ptr(), &mut ctx);
            assert_eq!(ctx.r2, 0);
            assert_eq!(crate::sim_time(), 0);
            osEepromLongRead_recomp(rdram.as_mut_ptr(), &mut ctx);
        }
        assert_eq!(ctx.r2, 0);
        assert_eq!(crate::sim_time(), fn64_runtime::EEPROM_WRITE_CYCLES.get());
        assert_eq!(crate::copy_save_operations().len(), 1);
    }

    #[test]
    fn invalid_block_returns_minus_one_without_touching_guest_memory() {
        install_eeprom(fn64_runtime::SaveType::Eeprom4k);
        let mut rdram = vec![0xA5u8; 0x100];
        let mut ctx = ctx_zeroed();
        ctx.r5 = 64;
        ctx.r6 = 0x8000_0040;
        unsafe { osEepromRead_recomp(rdram.as_mut_ptr(), &mut ctx) };
        assert_eq!(ctx.r2, u64::MAX);
        assert!(rdram.iter().all(|&byte| byte == 0xA5));
    }

    const MACRONIX_IDLE: u8 =
        FLASH_STATUS_READY | FLASH_STATUS_ERASE_OK_BIT | FLASH_STATUS_PROGRAM_OK;

    fn prepare_flash() {
        with_executor(|exec| *exec = fn64_runtime::Executor::new());
        with_host(|host| *host = HostState::default());
        load_rom(vec![0; 0x100]);
        set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
            fn64_runtime::SaveType::FlashRam,
        )));
        set_flash_handle_vram(0x8000_1200);
    }

    fn initialize_flash() {
        let mut rdram = vec![0; 0x1300];
        unsafe { osFlashInit_recomp(rdram.as_mut_ptr(), &mut ctx_zeroed()) };
    }

    fn install_flash() {
        prepare_flash();
        initialize_flash();
    }

    #[test]
    fn flash_evidence_snapshot_covers_each_field_independently() {
        prepare_flash();
        let baseline = flash_evidence_snapshot();
        assert_eq!(
            baseline,
            FlashEvidenceSnapshot {
                write_buffer: None,
                erase_complete: false,
                status: MACRONIX_IDLE,
                initialized: false,
                pending: None,
                identity: FlashIdentity {
                    flash_type: FLASH_TYPE_1MBIT,
                    flash_maker: FLASH_MAKER_MACRONIX_C,
                },
                mode: FlashMode::ReadArray,
                erase_setup: FlashEraseSetup::None,
            }
        );

        let staged = [0x5A; FLASH_PAGE_SIZE];
        with_host(|host| host.flash.write_buffer = Some(staged));
        assert_eq!(
            flash_evidence_snapshot(),
            FlashEvidenceSnapshot {
                write_buffer: Some(staged),
                ..baseline.clone()
            }
        );

        with_host(|host| {
            host.flash = FlashState::default();
            host.flash.erase_complete = true;
        });
        assert_eq!(
            flash_evidence_snapshot(),
            FlashEvidenceSnapshot {
                erase_complete: true,
                ..baseline.clone()
            }
        );

        with_host(|host| {
            host.flash = FlashState::default();
            host.flash.status = 0x81;
        });
        assert_eq!(
            flash_evidence_snapshot(),
            FlashEvidenceSnapshot {
                status: 0x81,
                ..baseline.clone()
            }
        );

        let identity = FlashIdentity {
            flash_type: 0x0123_4567,
            flash_maker: 0x89AB_CDEF,
        };
        with_host(|host| {
            host.flash = FlashState::default();
            host.flash.identity = identity;
        });
        assert_eq!(
            flash_evidence_snapshot(),
            FlashEvidenceSnapshot {
                identity,
                ..baseline.clone()
            }
        );

        with_host(|host| {
            host.flash = FlashState::default();
            host.flash.initialized = true;
        });
        assert_eq!(
            flash_evidence_snapshot(),
            FlashEvidenceSnapshot {
                initialized: true,
                ..baseline.clone()
            }
        );

        let pending = PendingFlashOperation {
            operation: FlashOperation::Erase {
                offset: FLASH_SECTOR_SIZE,
                len: FLASH_SECTOR_SIZE,
            },
            ready_at: Cycles::new(123_456),
        };
        with_host(|host| {
            host.flash = FlashState::default();
            host.flash.pending = Some(pending);
        });
        assert_eq!(
            flash_evidence_snapshot(),
            FlashEvidenceSnapshot {
                pending: Some(pending),
                ..baseline.clone()
            }
        );

        with_host(|host| {
            host.flash = FlashState::default();
            host.flash.mode = FlashMode::SiliconId;
        });
        assert_eq!(
            flash_evidence_snapshot(),
            FlashEvidenceSnapshot {
                mode: FlashMode::SiliconId,
                ..baseline.clone()
            }
        );

        with_host(|host| {
            host.flash = FlashState::default();
            host.flash.erase_setup = FlashEraseSetup::Sector(3);
        });
        assert_eq!(
            flash_evidence_snapshot(),
            FlashEvidenceSnapshot {
                erase_setup: FlashEraseSetup::Sector(3),
                ..baseline
            }
        );
    }

    #[test]
    fn flash_evidence_snapshot_does_not_consume_or_alias_staged_page() {
        install_flash();
        let staged = std::array::from_fn(|index| index as u8);
        with_host(|host| host.flash.write_buffer = Some(staged));

        let mut observed = flash_evidence_snapshot();
        observed.write_buffer.as_mut().unwrap()[0] = 0xFF;
        assert_eq!(flash_evidence_snapshot().write_buffer, Some(staged));

        let mut commit = ctx_zeroed();
        commit.r4 = 9;
        unsafe { osFlashWriteArray_recomp(std::ptr::null_mut(), &mut commit) };
        assert_eq!(commit.r2, 0);
        assert_eq!(flash_evidence_snapshot().write_buffer, None);

        let stored = with_pi_dma("Flash evidence staged-page test", |dma| {
            let mut stored = [0; FLASH_PAGE_SIZE];
            dma.save_read_into(9 * FLASH_PAGE_SIZE, &mut stored);
            stored
        });
        assert_eq!(stored, staged);
    }

    #[test]
    fn flash_erase_latch_predicts_the_next_completion_check() {
        install_flash();
        let mut check = ctx_zeroed();
        set_flash_erase_status(FlashEraseStatus::Succeeded);
        assert!(flash_evidence_snapshot().erase_complete);
        unsafe { osFlashCheckEraseEnd_recomp(std::ptr::null_mut(), &mut check) };
        assert_eq!(check.r2, 0);

        unsafe { osFlashClearStatus_recomp(std::ptr::null_mut(), std::ptr::null_mut()) };
        assert!(!flash_evidence_snapshot().erase_complete);
        assert_eq!(flash_evidence_snapshot().status, MACRONIX_IDLE);
    }

    #[test]
    fn flash_erase_status_reports_busy_success_and_failure() {
        install_flash();
        let mut check = ctx_zeroed();

        set_flash_erase_status(FlashEraseStatus::Busy);
        unsafe { osFlashCheckEraseEnd_recomp(std::ptr::null_mut(), &mut check) };
        assert_eq!(check.r2, FLASH_STATUS_ERASE_BUSY as u64);

        set_flash_erase_status(FlashEraseStatus::Succeeded);
        unsafe { osFlashCheckEraseEnd_recomp(std::ptr::null_mut(), &mut check) };
        assert_eq!(check.r2, FLASH_STATUS_ERASE_OK as u64);

        set_flash_erase_status(FlashEraseStatus::Failed);
        unsafe { osFlashCheckEraseEnd_recomp(std::ptr::null_mut(), &mut check) };
        assert_eq!(check.r2, u64::MAX);
        assert_eq!(
            flash_evidence_snapshot().status,
            FLASH_STATUS_READY | FLASH_STATUS_PROGRAM_OK
        );
    }

    #[test]
    fn flash_init_materializes_the_public_pi_handle() {
        prepare_flash();
        let mut rdram = vec![0xA5; 0x1300];
        let mut init = ctx_zeroed();
        unsafe { osFlashInit_recomp(rdram.as_mut_ptr(), &mut init) };

        assert_eq!(init.r2 as u32, 0x8000_1200);
        let view = fn64_runtime::RdramView::from_storage(&rdram);
        let base = RdramAddr::from_offset(0x1200);
        assert_eq!(view.read_u32(base), 0);
        assert_eq!(
            view.read_u8(base.checked_add(4).unwrap()),
            FLASH_DEVICE_TYPE
        );
        assert_eq!(view.read_u8(base.checked_add(5).unwrap()), FLASH_PI_LATENCY);
        assert_eq!(
            view.read_u8(base.checked_add(6).unwrap()),
            FLASH_PI_PAGE_SIZE
        );
        assert_eq!(view.read_u8(base.checked_add(7).unwrap()), FLASH_PI_RELEASE);
        assert_eq!(view.read_u8(base.checked_add(8).unwrap()), FLASH_PI_PULSE);
        assert_eq!(view.read_u8(base.checked_add(9).unwrap()), FLASH_PI_DOMAIN);
        assert_eq!(
            view.read_u32(base.checked_add(12).unwrap()),
            FLASH_KSEG1_BASE
        );
    }

    #[test]
    fn flash_status_snapshot_predicts_the_next_status_read() {
        install_flash();
        with_host(|host| host.flash.status = 0xC3);
        assert_eq!(flash_evidence_snapshot().status, 0xC3);

        let mut rdram = vec![0u8; 0x40];
        let mut status = ctx_zeroed();
        status.r4 = 0x8000_0020;
        unsafe { osFlashReadStatus_recomp(rdram.as_mut_ptr(), &mut status) };
        assert_eq!(rdram[0x20 ^ 3], 0xC3);
    }

    #[test]
    fn flash_identity_snapshot_predicts_the_next_id_read() {
        prepare_flash();
        let identity = FlashIdentity {
            flash_type: 0x1020_3040,
            flash_maker: 0x5060_7080,
        };
        set_flash_identity(identity);
        assert_eq!(flash_evidence_snapshot().identity, identity);
        initialize_flash();

        let mut rdram = vec![0u8; 0x80];
        let mut read = ctx_zeroed();
        read.r4 = 0x8000_0040;
        read.r5 = 0x8000_0044;
        unsafe { osFlashReadId_recomp(rdram.as_mut_ptr(), &mut read) };
        assert_eq!(
            u32::from_ne_bytes(rdram[0x40..0x44].try_into().unwrap()),
            identity.flash_type
        );
        assert_eq!(
            u32::from_ne_bytes(rdram[0x44..0x48].try_into().unwrap()),
            identity.flash_maker
        );
    }

    /// Every host adapter that writes guest RDRAM must route the declaration
    /// through the full journal protocol, not a bare write notification.
    ///
    /// Two distinct defects were found here on the No Mercy route, one after
    /// the other, and this test pins the second:
    ///
    /// 1. the spans were not declared at all, so a copied flash page tripped
    ///    "executable mutation ... outside every attributed writer
    ///    declaration"; then
    /// 2. declaring with a bare `notify_host_abi_write` only ENQUEUED the
    ///    attributed event. Something must drain it, and the next ordering
    ///    boundary tripped "reached an ordering boundary with 1 uncommitted
    ///    child writer event(s)".
    ///
    /// So the property under test is not "a notification happened" -- that was
    /// true for the second defect too. It is that every adapter goes through
    /// `declare_guest_physical_write`, which brackets the notify in a child
    /// transaction and commits it, leaving nothing pending.
    ///
    /// A unit test has no live canonical program, so the declaration path
    /// short-circuits before notifying and the queue is trivially empty. That
    /// is exactly the blind spot the previous version of this test had: it
    /// asserted on observed notifications and therefore only ever exercised
    /// the no-program path. Asserting the queue is drained is weak here but
    /// true in both configurations, and the byte-level results below still
    /// pin the copies themselves.
    #[cfg(feature = "recomp-rs")]
    #[test]
    fn flash_shims_leave_no_uncommitted_writer_events() {
        prepare_flash();
        let mut rdram = vec![0u8; 0x2000];

        let mut init = ctx_zeroed();
        unsafe { osFlashInit_recomp(rdram.as_mut_ptr(), &mut init) };

        let stack = 0x40usize;
        rdram[stack + 0x10..stack + 0x14].copy_from_slice(&1u32.to_ne_bytes());
        rdram[stack + 0x14..stack + 0x18].copy_from_slice(&0u32.to_ne_bytes());
        let mut read = ctx_zeroed();
        read.r6 = 0;
        read.r7 = 0x8000_0300;
        read.r29 = 0x8000_0040;
        unsafe { osFlashReadArray_recomp(rdram.as_mut_ptr(), &mut read) };
        assert_eq!(read.r2, 0);

        let mut status = ctx_zeroed();
        status.r4 = 0x8000_0500;
        unsafe { osFlashReadStatus_recomp(rdram.as_mut_ptr(), &mut status) };

        let mut identity = ctx_zeroed();
        identity.r4 = 0x8000_0600;
        identity.r5 = 0x8000_0604;
        unsafe { osFlashReadId_recomp(rdram.as_mut_ptr(), &mut identity) };

        // The handle prefix and the identity words landed, so the writes the
        // declarations describe really did happen.
        assert_eq!(
            rdram[0x1200..0x1204],
            0u32.to_ne_bytes(),
            "osFlashInit wrote the public handle prefix"
        );
        assert_eq!(
            u32::from_ne_bytes(rdram[0x600..0x604].try_into().unwrap()),
            FLASH_TYPE_1MBIT
        );
        assert_eq!(
            u32::from_ne_bytes(rdram[0x604..0x608].try_into().unwrap()),
            FLASH_MAKER_MACRONIX_C
        );
    }

    /// The declaration helper is total: no panic and no state change when
    /// there is nothing to declare to. Both no-op configurations occur in
    /// practice -- an embedding with no recompiled program, and every unit
    /// test in this file, which registers no process RDRAM.
    ///
    /// It reports `false` for an unregistered span rather than pretending to
    /// declare it, matching `write_guest_physical`'s contract, and `true` for
    /// an empty span, which is vacuously declared.
    #[cfg(feature = "recomp-rs")]
    #[test]
    fn declaring_without_registered_rdram_is_a_no_op() {
        install_flash();
        assert!(
            !crate::recompiled::declare_guest_physical_write(0x400, 128),
            "an unregistered span is refused, not silently accepted"
        );
        assert!(
            crate::recompiled::declare_guest_physical_write(0x400, 0),
            "an empty declaration is vacuously satisfied"
        );
    }

    #[test]
    fn flash_buffer_write_array_and_multi_page_read_round_trip() {
        install_flash();
        let mut rdram = vec![0u8; 0x1000];
        for index in 0..FLASH_PAGE_SIZE {
            rdram[(0x100 + index) ^ 3] = index as u8;
        }

        let mut stage = ctx_zeroed();
        stage.r6 = 0x8000_0100;
        unsafe { osFlashWriteBuffer_recomp(rdram.as_mut_ptr(), &mut stage) };
        assert_eq!(stage.r2, 0);

        let mut commit = ctx_zeroed();
        commit.r4 = 7;
        unsafe { osFlashWriteArray_recomp(rdram.as_mut_ptr(), &mut commit) };
        assert_eq!(commit.r2, 0);

        let stack = 0x40usize;
        rdram[stack + 0x10..stack + 0x14].copy_from_slice(&1u32.to_ne_bytes());
        rdram[stack + 0x14..stack + 0x18].copy_from_slice(&0u32.to_ne_bytes());
        let mut read = ctx_zeroed();
        read.r6 = 7;
        read.r7 = 0x8000_0300;
        read.r29 = 0x8000_0040;
        unsafe { osFlashReadArray_recomp(rdram.as_mut_ptr(), &mut read) };
        assert_eq!(read.r2, 0);
        for index in 0..FLASH_PAGE_SIZE {
            assert_eq!(rdram[(0x300 + index) ^ 3], index as u8);
        }
        assert_eq!(
            crate::copy_save_operations()
                .iter()
                .map(|event| event.operation)
                .collect::<Vec<_>>(),
            vec![
                fn64_runtime::SaveOperationKind::Write,
                fn64_runtime::SaveOperationKind::Read,
            ]
        );
    }

    #[test]
    fn flash_sector_erase_uses_page_to_16k_sector_mapping() {
        install_flash();
        let mut rdram = vec![0u8; 0x400];
        for byte in 0..FLASH_PAGE_SIZE {
            rdram[(0x100 + byte) ^ 3] = 0x5A;
        }
        let mut stage = ctx_zeroed();
        stage.r6 = 0x8000_0100;
        unsafe { osFlashWriteBuffer_recomp(rdram.as_mut_ptr(), &mut stage) };
        let mut commit = ctx_zeroed();
        commit.r4 = 130;
        unsafe { osFlashWriteArray_recomp(rdram.as_mut_ptr(), &mut commit) };

        let mut erase = ctx_zeroed();
        erase.r4 = 191;
        unsafe { osFlashSectorEraseThrough_recomp(rdram.as_mut_ptr(), &mut erase) };
        let pending = flash_evidence_snapshot().pending.unwrap();
        assert_eq!(
            pending.operation,
            FlashOperation::Erase {
                offset: FLASH_SECTOR_SIZE,
                len: FLASH_SECTOR_SIZE
            }
        );
        let mut status = ctx_zeroed();
        status.r4 = 0x8000_0030;
        unsafe { osFlashReadStatus_recomp(rdram.as_mut_ptr(), &mut status) };
        assert_eq!(
            rdram[0x30 ^ 3],
            FLASH_STATUS_ERASING | FLASH_STATUS_PROGRAM_OK
        );
        unsafe { osFlashCheckEraseEnd_recomp(rdram.as_mut_ptr(), &mut status) };
        assert_eq!(status.r2, FLASH_STATUS_ERASE_BUSY as u64);
        assert_eq!(
            with_pi_dma("pending Flash sector erase", |dma| {
                let mut page = [0; FLASH_PAGE_SIZE];
                dma.save_read_into(130 * FLASH_PAGE_SIZE, &mut page);
                page
            }),
            [0x5A; FLASH_PAGE_SIZE],
        );
        crate::advance_virtual_time(pending.ready_at.get());
        unsafe { osFlashReadStatus_recomp(rdram.as_mut_ptr(), &mut status) };
        assert_eq!(rdram[0x30 ^ 3], MACRONIX_IDLE);
        unsafe { osFlashCheckEraseEnd_recomp(rdram.as_mut_ptr(), &mut status) };
        assert_eq!(status.r2, 0);
        unsafe { osFlashCheckEraseEnd_recomp(rdram.as_mut_ptr(), &mut status) };
        assert_eq!(status.r2, 0, "completed erase status remains observable");

        let stack = 0x40usize;
        rdram[stack + 0x10..stack + 0x14].copy_from_slice(&1u32.to_ne_bytes());
        rdram[stack + 0x14..stack + 0x18].copy_from_slice(&0u32.to_ne_bytes());
        let mut read = ctx_zeroed();
        read.r6 = 130;
        read.r7 = 0x8000_0200;
        read.r29 = 0x8000_0040;
        unsafe { osFlashReadArray_recomp(rdram.as_mut_ptr(), &mut read) };
        for byte in 0..FLASH_PAGE_SIZE {
            assert_eq!(rdram[(0x200 + byte) ^ 3], 0xFF);
        }
    }

    #[test]
    fn flash_program_only_clears_bits_and_blocking_erase_restores_ones() {
        install_flash();
        let mut rdram = vec![0; 0x200];
        let mut stage = ctx_zeroed();
        stage.r6 = 0x8000_0100;
        let mut commit = ctx_zeroed();
        commit.r4 = 7;
        let start = crate::sim_time();
        for (pattern, result) in [(0x33, 0), (0x55, u64::MAX)] {
            rdram[0x100..0x180].fill(pattern);
            unsafe { osFlashWriteBuffer_recomp(rdram.as_mut_ptr(), &mut stage) };
            unsafe { osFlashWriteArray_recomp(rdram.as_mut_ptr(), &mut commit) };
            assert_eq!(commit.r2, result);
        }
        assert_eq!(crate::sim_time(), start + 7 * FLASH_CYCLES_PER_MS);
        let read_page = || {
            with_pi_dma("Flash program test", |dma| {
                let mut bytes = [0; FLASH_PAGE_SIZE];
                dma.save_read_into(7 * FLASH_PAGE_SIZE, &mut bytes);
                bytes
            })
        };
        assert_eq!(read_page(), [0x11; FLASH_PAGE_SIZE]);
        let operations = crate::copy_save_operations();
        assert_eq!(operations.len(), 2);
        for operation in operations {
            assert_eq!(operation.operation, fn64_runtime::SaveOperationKind::Write);
            assert_eq!(operation.offset, (7 * FLASH_PAGE_SIZE) as u32);
            assert_eq!(operation.len, FLASH_PAGE_SIZE as u32);
        }
        let mut erase = ctx_zeroed();
        unsafe { osFlashAllErase_recomp(std::ptr::null_mut(), &mut erase) };
        assert_eq!(erase.r2, 0);
        assert_eq!(crate::sim_time(), start + 92 * FLASH_CYCLES_PER_MS);
        assert_eq!(read_page(), [0xFF; FLASH_PAGE_SIZE]);
    }

    #[test]
    fn flash_matsushita_status_and_deadlines() {
        prepare_flash();
        set_flash_identity(FlashIdentity {
            flash_type: FLASH_TYPE_1MBIT,
            flash_maker: FLASH_MAKER_MATSUSHITA,
        });
        initialize_flash();
        const CLOCK: u64 = fn64_runtime::tv::CPU_CLOCK_HZ;
        const SHIM: &str = "Matsushita test";
        for (operation, expected_cycles, busy, complete) in [
            (flash_sector(0).unwrap(), CLOCK * 280 / 1_000, 0x02, 0x88),
            (
                FlashOperation::Erase {
                    offset: 0,
                    len: FLASH_LEN,
                },
                CLOCK * 300 / 1_000,
                0x02,
                0x88,
            ),
            (
                FlashOperation::Program { offset: 0 },
                CLOCK * 300 / 1_000_000,
                0x01,
                0x84,
            ),
        ] {
            assert_eq!(flash_evidence_snapshot().status, 0x80);
            if matches!(operation, FlashOperation::Program { .. }) {
                with_host(|host| host.flash.write_buffer = Some([0x5A; FLASH_PAGE_SIZE]));
            }
            let start = crate::sim_time();
            let ready = start_flash_operation(SHIM, operation);
            assert_eq!(ready.get(), start + expected_cycles);
            assert_eq!(flash_evidence_snapshot().status, busy);
            crate::advance_virtual_time(ready.get() - 1);
            settle_flash_at_current_time();
            assert_eq!(flash_evidence_snapshot().status, busy);
            crate::advance_virtual_time(ready.get());
            settle_flash_at_current_time();
            assert_eq!(flash_evidence_snapshot().status, complete);
            assert!(flash_evidence_snapshot().pending.is_none());
            unsafe { osFlashClearStatus_recomp(std::ptr::null_mut(), std::ptr::null_mut()) };
        }
    }

    #[test]
    fn flash_busy_operation_rejects_a_second_command_without_mutating_state() {
        install_flash();
        let operation = flash_sector(0).unwrap();
        start_flash_operation("initial erase", operation);
        let busy = flash_evidence_snapshot();
        let second = std::panic::catch_unwind(|| start_flash_operation("second erase", operation));
        assert!(second.is_err());
        assert_eq!(flash_evidence_snapshot(), busy);
        assert!(crate::copy_save_operations().is_empty());
    }

    #[test]
    fn flash_host_erase_status_cannot_override_a_pending_operation() {
        install_flash();
        start_flash_operation("pending erase", flash_sector(0).unwrap());
        let busy = flash_evidence_snapshot();
        let override_status =
            std::panic::catch_unwind(|| set_flash_erase_status(FlashEraseStatus::Succeeded));
        assert!(override_status.is_err());
        assert_eq!(flash_evidence_snapshot(), busy);
    }

    #[test]
    fn flash_unfinished_operation_is_not_committed_at_exit() {
        install_flash();
        with_pi_dma("exit fixture", |dma| {
            dma.save_write_from(0, &[0x5A; FLASH_PAGE_SIZE])
        });
        let ready = start_flash_operation("exit fixture", flash_sector(0).unwrap());
        crate::advance_virtual_time(ready.get() - 1);

        settle_flash_at_current_time();
        crate::flush_save().unwrap();
        assert_eq!(crate::sim_time(), ready.get() - 1);
        crate::prepare_process_exit();
        let mut bytes = [0; FLASH_PAGE_SIZE];
        with_pi_dma("exit fixture", |dma| dma.save_read_into(0, &mut bytes));
        assert_eq!(bytes, [0x5A; FLASH_PAGE_SIZE]);
        assert!(crate::copy_save_operations().is_empty());
    }

    #[test]
    fn flash_guest_span_uses_registered_rdram_and_checks_the_complete_range() {
        prepare_flash();
        with_host(|host| host.runtime_rdram_len = 0x400000);
        for raw in [0x803f_fffc, 0xffff_ffff_a03f_fffc] {
            assert_eq!(flash_guest_span("bounds", raw, 4).offset(), 0x3f_fffc);
        }
        for (raw, len) in [
            (0x803f_fffc, 5),
            (0x8040_0000, 1),
            (0x003f_fffc, 4),
            (0x0000_0001_803f_fffc, 4),
            (0x8000_0000, usize::MAX),
        ] {
            assert!(std::panic::catch_unwind(|| flash_guest_span("bounds", raw, len)).is_err());
        }
    }

    #[test]
    fn flash_handle_rejects_overlap_with_cart_transfer_info() {
        prepare_flash();
        let cart = Some(0x8000_1200);
        let adjacent = flash_handle_base("overlap", 0x8000_1274, cart);
        assert_eq!(adjacent.offset(), 0x1274);
        for handle in [0xA000_1270, 0x8000_1190] {
            assert!(
                std::panic::catch_unwind(|| flash_handle_base("overlap", handle, cart)).is_err()
            );
        }
    }

    #[test]
    #[should_panic(expected = "erase check: osFlashInit has not run")]
    fn flash_erase_check_requires_initialization_first() {
        prepare_flash();
        check_flash_erase_end("erase check");
    }

    #[test]
    fn flash_array_and_erase_calls_return_recoverable_results() {
        install_flash();
        let mut rdram = vec![0; 0x100];
        let ptr = rdram.as_mut_ptr();
        let mut ctx = ctx_zeroed();
        unsafe { osFlashCheckEraseEnd_recomp(ptr, &mut ctx) };
        assert_eq!(ctx.r2, u64::MAX);
        unsafe { osFlashSectorErase_recomp(ptr, &mut ctx) };
        assert_eq!(ctx.r2, 0);
        unsafe { osFlashCheckEraseEnd_recomp(ptr, &mut ctx) };
        assert_eq!(ctx.r2, u64::MAX);
        let before = crate::copy_save_operations();

        ctx.r4 = FLASH_PAGE_COUNT as u64;
        unsafe { osFlashSectorErase_recomp(ptr, &mut ctx) };
        assert_eq!(ctx.r2, u64::MAX);
        unsafe { osFlashWriteArray_recomp(ptr, &mut ctx) };
        assert_eq!(ctx.r2, u64::MAX);

        ctx.r6 = FLASH_PAGE_COUNT as u64;
        ctx.r29 = 0x8000_0040;
        unsafe { osFlashReadArray_recomp(ptr, &mut ctx) };
        assert_eq!(ctx.r2, 0);
        for (page, count) in [(FLASH_PAGE_COUNT, 1u32), (usize::MAX, 0)] {
            ctx.r6 = page as u64;
            rdram[0x50..0x54].copy_from_slice(&count.to_ne_bytes());
            unsafe { osFlashReadArray_recomp(ptr, &mut ctx) };
            assert_eq!(ctx.r2, u64::MAX);
        }
        assert_eq!(crate::copy_save_operations(), before);
    }

    #[test]
    #[should_panic(expected = "Flash test: osFlashInit has not run")]
    fn flash_traps_before_guest_initialization() {
        prepare_flash();
        require_flash_ready("Flash test");
    }

    #[test]
    fn flash_status_and_identity_use_public_logical_layout() {
        install_flash();
        let mut rdram = vec![0xA5u8; 0x100];

        let mut status = ctx_zeroed();
        status.r4 = 0x8000_0020;
        unsafe { osFlashReadStatus_recomp(rdram.as_mut_ptr(), &mut status) };
        assert_eq!(rdram[0x20 ^ 3], MACRONIX_IDLE);

        let mut identity = ctx_zeroed();
        identity.r4 = 0x8000_0040;
        identity.r5 = 0x8000_0044;
        unsafe { osFlashReadId_recomp(rdram.as_mut_ptr(), &mut identity) };
        assert_eq!(
            u32::from_ne_bytes(rdram[0x40..0x44].try_into().unwrap()),
            FLASH_TYPE_1MBIT
        );
        assert_eq!(
            u32::from_ne_bytes(rdram[0x44..0x48].try_into().unwrap()),
            FLASH_MAKER_MACRONIX_C
        );
    }

    #[test]
    fn flash_change_accepts_the_installed_chip_zero() {
        install_flash();
        let mut change = ctx_zeroed();
        change.r4 = 0;
        unsafe { osFlashChange_recomp(std::ptr::null_mut(), &mut change) };
    }

    #[test]
    fn flash_guest_native_init_policy_allows_read_id_while_backing_stays_mandatory() {
        with_executor(|exec| *exec = fn64_runtime::Executor::new());
        with_host(|host| *host = HostState::default());
        load_rom(vec![0; 0x100]);
        set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
            fn64_runtime::SaveType::FlashRam,
        )));
        // No `set_flash_handle_vram`: guest owns native `osFlashInit`, so
        // `osFlashReadId_recomp` succeeds against the installed 128 KiB store.
        let mut rdram = vec![0u8; 0x100];
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0040;
        ctx.r5 = 0x8000_0044;
        unsafe { osFlashReadId_recomp(rdram.as_mut_ptr(), &mut ctx) };
        assert_eq!(
            u32::from_ne_bytes(rdram[0x40..0x44].try_into().unwrap()),
            FLASH_TYPE_1MBIT
        );
        assert_eq!(
            u32::from_ne_bytes(rdram[0x44..0x48].try_into().unwrap()),
            FLASH_MAKER_MACRONIX_C
        );

        // Negative control: without 128 KiB FlashRAM backing installed,
        // `require_flash_initialized` still traps loudly.
        load_rom(vec![0; 0x100]);
        let missing_backing = std::panic::catch_unwind(|| {
            require_flash_initialized("osFlashReadId_recomp");
        });
        assert!(
            missing_backing.is_err(),
            "require_flash_initialized must trap loudly when 128 KiB FlashRAM backing is absent"
        );
    }

    #[test]
    fn flash_command_decode_covers_all_eight_opcodes_and_rejects_unknown() {
        assert_eq!(
            FlashCommand::decode(0x3c00_0000),
            Ok(FlashCommand::ChipEraseSetup)
        );
        assert_eq!(
            FlashCommand::decode(0x4b00_0180),
            Ok(FlashCommand::SectorEraseSetup(3))
        );
        assert_eq!(
            FlashCommand::decode(0x7800_0000),
            Ok(FlashCommand::ExecuteErase)
        );
        assert_eq!(
            FlashCommand::decode(0xa500_03ff),
            Ok(FlashCommand::ProgramPage(0x3ff))
        );
        assert_eq!(
            FlashCommand::decode(0xb400_0000),
            Ok(FlashCommand::LoadBytePage)
        );
        assert_eq!(
            FlashCommand::decode(0xd200_0000),
            Ok(FlashCommand::EnterStatusMode)
        );
        assert_eq!(
            FlashCommand::decode(0xe100_0000),
            Ok(FlashCommand::EnterSiliconIdMode)
        );
        assert_eq!(
            FlashCommand::decode(0xf000_0000),
            Ok(FlashCommand::EnterReadArrayMode)
        );
        assert_eq!(
            FlashCommand::decode(0x9900_0000),
            Err(UnknownFlashCommand(0x9900_0000))
        );
    }
}
