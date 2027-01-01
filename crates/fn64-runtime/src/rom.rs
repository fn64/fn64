//! The PI/ROM seam: a read-only byte source (`RomStorage`) plus the DMA
//! completion model `osEPiStartDma`/`osCartRomInit`-family shims drive.
//!
//! ## Provenance
//!
//! Semantics below come from: the public libultra manual's PI Manager /
//! Cartridge Domain sections (`osCartRomInit`, `osEPiStartDma`,
//! `osCreatePiManager`, `osVirtualToPhysical`'s documented KSEG0/1
//! translation role); `aki-recomp/runtime/ABI-SURFACE.md`'s mechanically
//! extracted call-site evidence (section (a)'s `_recomp` shim inventory);
//! and `aki-recomp/runtime/M1-WORKLIST.md`'s rung-cited call shapes (rung
//! 9's `osCreatePiManager` identification, rung 10b's `osCartRomInit`
//! correction and its direct `osEPiStartDma` unblock). No GPL runtime PI/DMA
//! implementation was read -- this is a fresh design against the documented
//! libultra contract plus our own byte-cited call-site evidence.
//!
//! ## Design: synchronous transfer primitive under a timed device fabric
//!
//! Real N64 `osEPiStartDma` is asynchronous: it kicks off a PI DMA and
//! returns immediately, with completion signaled later via a message posted
//! to a caller-supplied `OSMesgQueue` (the libultra manual's documented
//! "PI manager" pattern -- a dedicated thread owns the PI command queue and
//! posts completion messages, which is exactly `osCreatePiManager`'s
//! `cmdQ`/rung 9's identified role). `docs/DESIGN.md` section 2's "SI/PI
//! completion messages" design point says this directly: "DMA completion is
//! host-driven... and the correct model is 'post the completion message to
//! the registered OSMesgQueue, let the next coroutine-resume decision (not a
//! new host thread) pick up the woken thread.'"
//!
//! `PiDma::start_dma` is the byte-transfer primitive invoked only when a
//! scheduled device event matures. `DeviceFabric` owns PI busy state and the
//! guest-cycle deadline, then calls this primitive while committing bytes,
//! clearing busy, raising MI, and producing a `DmaCompletion` in one ordered
//! transition. The ABI layer posts that completion through the executor's
//! single external-event path before a coroutine can resume. Keeping the
//! primitive here avoids an Executor dependency while no longer pretending
//! that an asynchronous public API completed at its call site.

use crate::device::Cycles;
use crate::pi_blocks::{PiAddresses, PiBlocks, PiBuffer, PiRead};
use crate::rdram::{RdramAddr, RdramPtr};
use crate::save::{
    EepromError, EepromKind, EepromStatus, SaveOperationEvent, SaveOperationKind, SaveStorage,
    SaveType, EEPROM_BLOCK_SIZE, EEPROM_WRITE_CYCLES,
};
use crate::trace::DmaDirection;

/// The logical-byte operations a PI transfer needs from the process's one
/// RDRAM allocation. Both the owning [`crate::rdram::Rdram`] and a checked
/// borrowed [`crate::rdram::RdramViewMut`] implement this interface, so an
/// ABI adapter never needs to fabricate a second RDRAM object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaWriterChannel {
    Pi,
    Si,
    Sp,
}

mod dma_memory_sealed {
    pub trait Sealed {}
}

pub trait DmaMemory: dma_memory_sealed::Sealed {
    /// Bytes of installed RDRAM. A transfer past them is out of range.
    fn installed_len(&self) -> usize;
    fn dma_write_bytes(&mut self, channel: DmaWriterChannel, offset: usize, data: &[u8]);
    fn dma_read_bytes_flat(&self, offset: usize, len: usize) -> Vec<u8>;
}

impl dma_memory_sealed::Sealed for crate::rdram::Rdram {}

impl DmaMemory for crate::rdram::Rdram {
    fn installed_len(&self) -> usize {
        self.len()
    }

    fn dma_write_bytes(&mut self, _channel: DmaWriterChannel, offset: usize, data: &[u8]) {
        Self::dma_write_bytes(self, offset, data);
    }

    fn dma_read_bytes_flat(&self, offset: usize, len: usize) -> Vec<u8> {
        Self::dma_read_bytes_flat(self, offset, len)
    }
}

impl dma_memory_sealed::Sealed for crate::rdram::RdramViewMut<'_> {}

impl DmaMemory for crate::rdram::RdramViewMut<'_> {
    fn installed_len(&self) -> usize {
        self.len()
    }

    fn dma_write_bytes(&mut self, _channel: DmaWriterChannel, offset: usize, data: &[u8]) {
        Self::dma_write_bytes(self, offset, data);
    }

    fn dma_read_bytes_flat(&self, offset: usize, len: usize) -> Vec<u8> {
        Self::dma_read_bytes_flat(self, offset, len)
    }
}

/// Call-scoped DMA access to the process's registered raw RDRAM allocation.
///
/// The callback is borrowed for the adapter's complete lifetime, so a caller
/// cannot retain this capability after the device boundary which owns its
/// write accounting has returned.
pub struct ProcessDmaMemory<'call> {
    storage: std::ptr::NonNull<u8>,
    len: usize,
    committed_write: &'call mut dyn FnMut(DmaWriterChannel, usize, usize),
    _call: std::marker::PhantomData<&'call mut [u8]>,
    _not_send_or_sync: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl<'call> ProcessDmaMemory<'call> {
    /// Construct a bounded adapter over the one process RDRAM allocation.
    ///
    /// # Safety
    /// `storage` must remain live and exclusively accessible for all `len`
    /// bytes until this adapter is dropped. `len` must describe complete
    /// native words because logical DMA bytes use the N64Recomp `offset ^ 3`
    /// lane mapping.
    pub unsafe fn from_raw_parts(
        storage: *mut u8,
        len: usize,
        committed_write: &'call mut dyn FnMut(DmaWriterChannel, usize, usize),
    ) -> Self {
        assert!(
            len.is_multiple_of(4),
            "process DMA RDRAM length {len:#x} must cover complete native words"
        );
        Self {
            storage: std::ptr::NonNull::new(storage)
                .expect("process DMA RDRAM pointer must not be null"),
            len,
            committed_write,
            _call: std::marker::PhantomData,
            _not_send_or_sync: std::marker::PhantomData,
        }
    }

    fn checked_logical_range(&self, offset: usize, len: usize, operation: &str) {
        let end = offset
            .checked_add(len)
            .unwrap_or_else(|| panic!("{operation}: process DMA RDRAM range overflow"));
        assert!(
            end <= self.len,
            "{operation}: logical RDRAM range [{offset:#x}, {end:#x}) exceeds process allocation length {:#x}",
            self.len
        );
    }
}

impl dma_memory_sealed::Sealed for ProcessDmaMemory<'_> {}

impl DmaMemory for ProcessDmaMemory<'_> {
    fn installed_len(&self) -> usize {
        self.len
    }

    fn dma_write_bytes(&mut self, channel: DmaWriterChannel, offset: usize, data: &[u8]) {
        self.checked_logical_range(offset, data.len(), "process DMA write");
        // SAFETY: construction checked a live non-null allocation, and the
        // complete logical range was preflighted above for this call.
        let storage = unsafe { RdramPtr::from_storage_ptr(self.storage.as_ptr()) };
        for (index, byte) in data.iter().copied().enumerate() {
            let logical = u32::try_from(offset + index)
                .expect("process DMA write address exceeds the RDRAM wire");
            // SAFETY: the complete logical range was preflighted above.
            unsafe {
                storage.write_u8(RdramAddr::from_offset(logical), byte);
            }
        }
        if !data.is_empty() {
            (self.committed_write)(channel, offset, data.len());
        }
    }

    fn dma_read_bytes_flat(&self, offset: usize, len: usize) -> Vec<u8> {
        self.checked_logical_range(offset, len, "process DMA read");
        // SAFETY: construction checked a live non-null allocation, and the
        // complete logical range was preflighted above for this call.
        let storage = unsafe { RdramPtr::from_storage_ptr(self.storage.as_ptr()) };
        (0..len)
            .map(|index| {
                let logical = u32::try_from(offset + index)
                    .expect("process DMA read address exceeds the RDRAM wire");
                // SAFETY: the complete logical range was preflighted above.
                unsafe { storage.read_u8(RdramAddr::from_offset(logical)) }
            })
            .collect()
    }
}

/// Unambiguous device-relative address carried by every PI transfer.
///
/// ROM offsets can exceed the numeric base of the raw SRAM physical window, so
/// a scalar threshold cannot distinguish a large ROM from a save transfer.
/// The public libultra PI manuals keep the cartridge handle/domain separate
/// from `devAddr`; this type preserves that distinction after address decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PiDeviceAddress {
    RomOffset(u32),
    SramOffset(u32),
    /// Offset into Domain-1 Address-3 (`0x1FD0_0000..=0xFFFF_FFFF`), where a
    /// retail cartridge decodes nothing: reads return open bus and writes
    /// are discarded (ISC ares `n64/pi/bus.hpp` `busRead`/`busWrite`).
    Dom1Addr3Offset(u32),
}

/// Physical PI bus base of Domain-2 Address-2 (`0x0800_0000..=0x0FFF_FFFF`,
/// cartridge SRAM / FlashRAM space).
pub const PI_DOM2_ADDR2_BASE: u32 = 0x0800_0000;

/// Physical PI bus base of Domain-1 Address-3.
pub const PI_DOM1_ADDR3_BASE: u32 = 0x1FD0_0000;

impl PiDeviceAddress {
    pub const fn offset(self) -> u32 {
        match self {
            Self::RomOffset(offset) | Self::SramOffset(offset) | Self::Dom1Addr3Offset(offset) => {
                offset
            }
        }
    }
}

/// Bytes a PI DMA reads from an unclaimed cartridge bus range starting at
/// physical `bus_start`: wholly past the end of mask ROM, or Domain-1
/// Address-3.
///
/// The PI DMA engine reads the AD16 bus one halfword at a time, and an
/// unclaimed halfword returns the low 16 bits of its own bus address (ISC
/// ares `n64/pi/bus.hpp` `busRead<Half>`: `unmapped = (address & 0xFFFF) |
/// (address << 16)`, truncated to 16 bits; `n64/pi/dma.cpp` advances
/// `pbusAddress` by two per halfword). A DMA that straddles the end of ROM
/// reads ROM bytes up to the end and these halfwords after it; see
/// [`PiDma::read_rom_dma_bytes`].
pub fn fill_open_bus_dma(bus_start: u32, buf: &mut [u8]) {
    // AD16 bus cycles address whole halfwords.
    let bus_start = bus_start & !1;
    for (index, byte) in buf.iter_mut().enumerate() {
        let halfword_address = bus_start.wrapping_add(index as u32 & !1);
        let [high, low] = (halfword_address as u16).to_be_bytes();
        *byte = if index & 1 == 0 { high } else { low };
    }
}

/// A read-only byte source for cartridge-domain PI reads. `fn64-shell` (or a
/// test) supplies the real implementation (an mmap'd/loaded ROM file);
/// `fn64-runtime` has no file I/O of its own, matching this crate's existing
/// "pure Rust core, no OS/file dependency" shape (`lib.rs`'s module doc: this
/// crate "has zero knowledge of fn64-abi's extern C surface... it is
/// deliberately the independently-testable core").
///
/// Read-only by design: real cartridge ROM is physically read-only memory;
/// there is no `write` method here to accidentally add, and no future caller
/// can bypass that by reaching for a different trait -- this is the only
/// ROM-reading seam in the crate.
pub trait RomStorage {
    /// Total ROM size in bytes.
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read `buf.len()` bytes starting at ROM byte offset `rom_offset` into
    /// `buf`. Panics (loud trap, not a silent short-read) if the requested
    /// range exceeds the ROM's real length -- a real cartridge DMA
    /// requesting an out-of-range address is a bug in the caller (or a
    /// mis-decoded `osPiHandle`), not a condition to paper over with zeros.
    fn read_into(&self, rom_offset: u32, buf: &mut [u8]);
}

/// A `RomStorage` backed by an in-memory byte slice (owned `Vec<u8>`) --
/// what `fn64-shell` uses once it has loaded the user's own ROM file (per
/// `README.md`'s "no game content ships in this repo" rule: the bytes come
/// from the user's own file, never checked in), and what this crate's own
/// tests use directly with synthetic bytes.
pub struct InMemoryRom {
    bytes: Vec<u8>,
}

impl InMemoryRom {
    pub fn new(bytes: Vec<u8>) -> Self {
        InMemoryRom { bytes }
    }
}

impl RomStorage for InMemoryRom {
    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn read_into(&self, rom_offset: u32, buf: &mut [u8]) {
        let start = rom_offset as usize;
        let end = start + buf.len();
        assert!(
            end <= self.bytes.len(),
            "InMemoryRom::read_into: range {start:#x}..{end:#x} exceeds ROM length {:#x} -- a \
             real cartridge DMA requesting past the end of ROM is a caller bug (mis-decoded PI \
             handle/offset), not something to silently truncate",
            self.bytes.len()
        );
        buf.copy_from_slice(&self.bytes[start..end]);
    }
}

// Direction of a PI DMA transfer, per `osEPiStartDma`'s documented `flag`
// argument (`OS_READ`/`OS_WRITE` in the public libultra manual). This
// module reuses `trace::DmaDirection` (imported above) rather than
// declaring a second, competing enum -- per `AGENTS.md`'s "mechanism over
// patch," a `DmaCompletion` value handed to `Executor::inject_event`/traced
// via `TraceKind::Dma` needs exactly one direction type, not two
// `DmaDirection`s that happen to share variant names and require a
// conversion at the call site. Cartridge ROM is read-only, while domain-2
// SRAM is writable. `try_start_dma` therefore returns a typed rejection for
// a ROM-domain `FromRdram` request and performs save-domain writes through
// the installed `SaveStorage`; callers never need to infer this distinction.

/// The result of a completed PI DMA, carrying exactly what the caller needs
/// to post a completion message through `Executor::inject_event` -- see
/// module doc's "async-looking API" design note. Deliberately does NOT post
/// the message itself (no `Executor` dependency in this crate).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaCompletion {
    pub direction: DmaDirection,
    pub dram_addr: RdramAddr,
    pub device: PiDeviceAddress,
    pub len: u32,
}

impl DmaCompletion {
    /// Where a device-to-RDRAM transfer put its bytes; `None` the other way.
    pub fn blocks(&self) -> Option<PiBlocks> {
        (self.direction == DmaDirection::ToRdram)
            .then(|| PiBlocks::new(self.dram_addr.offset(), self.len))
    }

    pub(crate) fn addresses(&self, cart: u32) -> PiAddresses {
        match self.blocks() {
            Some(blocks) => blocks.addresses(cart),
            None => PiRead::new(self.dram_addr.offset(), self.len).addresses(cart),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PiDmaError {
    #[error("PI write targets read-only cartridge ROM at {device:?}")]
    ReadOnlyDevice { device: PiDeviceAddress },
}

/// The PI-manager-owned DMA engine. Exactly one exists per running game
/// (owned by whatever holds the `RomStorage`, e.g. `fn64-shell`'s top-level
/// state), mirroring real hardware's single PI bus -- there is only ever one
/// PI DMA in flight at a time on real N64 (the manual documents
/// `osCreatePiManager`'s command queue as serializing concurrent
/// `osEPiStartDma` requests onto one PI channel), which this module reflects
/// by taking `&mut self` for `start_dma` rather than allowing concurrent
/// calls to reason about interleaved transfers.
pub struct PiDma<R: RomStorage> {
    rom: R,
    pub(crate) buffer: PiBuffer,
    pub(crate) bus_latch: u32,
    /// Cartridge storage shared by the PI and Joybus protocol implementations.
    save: Option<Box<dyn SaveStorage>>,
    pending_eeprom_write: Option<PendingEepromWrite>,
    /// Successful EEPROM storage actions and timed SRAM DMA commits observed
    /// at their authoritative boundaries. This history is release evidence,
    /// not future device state, so it is intentionally absent from snapshots.
    save_operations: Vec<SaveOperationEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingEepromWrite {
    offset: usize,
    data: [u8; EEPROM_BLOCK_SIZE],
    ready_at: Cycles,
}

/// Immutable view of an EEPROM programming operation that has been accepted
/// but has not reached its guest-cycle completion deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingEepromWriteSnapshot {
    pub offset: u32,
    pub data: [u8; EEPROM_BLOCK_SIZE],
    pub ready_at: Cycles,
}

crate::state_struct!(PendingEepromWrite { offset, data, ready_at });
crate::state_struct!(DmaCompletion { direction, dram_addr, device, len });
crate::state_enum!(PiDeviceAddress {
    0 => RomOffset { 0 offset },
    1 => SramOffset { 0 offset },
    2 => Dom1Addr3Offset { 0 offset },
});

impl<R: RomStorage> PiDma<R> {
    pub fn new(rom: R) -> Self {
        PiDma {
            rom,
            buffer: [0; 128],
            bus_latch: 0,
            save: None,
            pending_eeprom_write: None,
            save_operations: Vec::new(),
        }
    }

    /// A PIO transaction drives a whole word. Reading the diagnostic ports
    /// neither consumes the sample nor completes a posted write.
    pub fn latch_bus_word(&mut self, word: u32) -> u32 {
        self.bus_latch = word;
        word
    }

    /// The final 16-bit transfer drives both halves of the idle bus sample.
    pub fn latch_dma_tail(&mut self, bytes: &[u8]) {
        if let [.., hi, lo] = bytes {
            self.bus_latch = u32::from_be_bytes([*hi, *lo, *hi, *lo]);
        }
    }

    /// Register the cartridge save store. EEPROM is reached through Joybus
    /// only, even though its backing store also lives here.
    pub fn set_save(&mut self, save: Box<dyn SaveStorage>) {
        assert!(
            self.pending_eeprom_write.is_none(),
            "PiDma::set_save cannot replace a save store while an EEPROM write is pending"
        );
        self.save = Some(save);
    }

    pub fn has_save(&self) -> bool {
        self.save.is_some()
    }

    /// Flush and sync the installed save backing store, if one is attached.
    pub fn flush_save(&mut self) -> std::io::Result<()> {
        match self.save.as_deref_mut() {
            Some(save) => save.flush(),
            None => Ok(()),
        }
    }

    /// Installed save-device capacity, used by protocol probes to distinguish
    /// EEPROM types without duplicating ownership of the backing store.
    pub fn save_len(&self) -> Option<usize> {
        self.save.as_deref().map(SaveStorage::len)
    }

    /// Only PI-visible parts constrain Domain-2 DMA lengths and respond to I/O.
    pub(crate) fn dom2_save_len(&self) -> Option<usize> {
        self.save_len()
            .filter(|&len| EepromKind::from_byte_len(len).is_none())
    }

    /// Successful EEPROM reads, matured programming operations, and SRAM DMA
    /// commits in exact guest-cycle order. Raw and high-level callers enter
    /// through these primitives, so neither path needs shim-name heuristics.
    pub fn save_operations(&self) -> &[SaveOperationEvent] {
        &self.save_operations
    }

    /// Move completed EEPROM observations to the ABI's unified release log.
    /// Draining at each host boundary preserves same-cycle order relative to
    /// PFS, FlashRAM, and SRAM operations owned above this storage primitive.
    pub fn take_save_operations(&mut self) -> Vec<SaveOperationEvent> {
        std::mem::take(&mut self.save_operations)
    }

    /// Append one committed save operation to the runtime's chronological log
    /// (used by device-specific Domain-2 DMA controllers such as FlashRAM).
    pub fn push_save_operation(&mut self, event: SaveOperationEvent) {
        self.save_operations.push(event);
    }

    pub(crate) fn record_sram_dma_commit(&mut self, at: Cycles, completion: DmaCompletion) {
        let PiDeviceAddress::SramOffset(offset) = completion.device else {
            return;
        };
        if self.save_len() != Some(SaveType::SramBanked.byte_len()) {
            return;
        }
        self.save_operations.push(SaveOperationEvent {
            at,
            device: SaveType::SramBanked,
            operation: match completion.direction {
                DmaDirection::ToRdram => SaveOperationKind::Read,
                DmaDirection::FromRdram => SaveOperationKind::Write,
            },
            offset,
            len: completion.len,
        });
    }

    /// Copy the complete installed save image without changing device bytes.
    pub fn save_snapshot_bytes(&mut self) -> Option<Vec<u8>> {
        self.save.as_deref_mut().map(SaveStorage::snapshot_bytes)
    }

    pub fn pending_eeprom_write_snapshot(&self) -> Option<PendingEepromWriteSnapshot> {
        self.pending_eeprom_write
            .map(|pending| PendingEepromWriteSnapshot {
                offset: u32::try_from(pending.offset).expect("EEPROM pending offset exceeds u32"),
                data: pending.data,
                ready_at: pending.ready_at,
            })
    }

    pub(crate) fn pending_eeprom_write(&self) -> Option<PendingEepromWrite> {
        self.pending_eeprom_write
    }

    /// Install a save state's view of the save chip. Equal bytes are not
    /// rewritten, so a load that changes nothing leaves the save file alone.
    pub(crate) fn load_save_state(
        &mut self,
        bytes: Option<&[u8]>,
        pending: Option<PendingEepromWrite>,
    ) {
        if let (Some(save), Some(bytes)) = (self.save.as_deref_mut(), bytes) {
            if save.snapshot_bytes() != bytes {
                save.write_from(0, bytes);
            }
        }
        self.pending_eeprom_write = pending;
        self.save_operations.clear();
    }

    fn eeprom_kind(&self) -> Result<EepromKind, EepromError> {
        self.save_len()
            .and_then(EepromKind::from_byte_len)
            .ok_or(EepromError::NoDevice)
    }

    /// Commit a matured EEPROM programming operation. The pending payload is
    /// retained separately from the backing store so reads before the exact
    /// deadline cannot observe bytes hardware has only latched, not written.
    pub fn advance_eeprom_to(&mut self, now: Cycles) {
        let Some(pending) = self.pending_eeprom_write else {
            return;
        };
        if pending.ready_at > now {
            return;
        }
        let kind = self
            .eeprom_kind()
            .expect("a pending EEPROM write exists without an EEPROM store");
        self.pending_eeprom_write = None;
        self.save_mut("EEPROM write completion")
            .write_from(pending.offset, &pending.data);
        self.save_operations.push(SaveOperationEvent {
            at: pending.ready_at,
            device: kind.save_type(),
            operation: SaveOperationKind::Write,
            offset: u32::try_from(pending.offset).expect("EEPROM offset exceeds u32"),
            len: u32::try_from(EEPROM_BLOCK_SIZE).expect("EEPROM block size exceeds u32"),
        });
    }

    pub fn eeprom_status(&mut self, now: Cycles) -> Option<EepromStatus> {
        self.advance_eeprom_to(now);
        let kind = self.eeprom_kind().ok()?;
        Some(EepromStatus {
            kind,
            busy: self.pending_eeprom_write.is_some(),
        })
    }

    pub fn eeprom_busy_until(&mut self, now: Cycles) -> Option<Cycles> {
        self.advance_eeprom_to(now);
        self.pending_eeprom_write.map(|pending| pending.ready_at)
    }

    /// Read one physical Joybus block. A 4-Kbit part ignores the upper two
    /// block-address bits; callers implementing libultra's stricter API range
    /// contract validate before entering this hardware-level operation.
    pub fn eeprom_read_block(
        &mut self,
        now: Cycles,
        block: u8,
    ) -> Result<[u8; EEPROM_BLOCK_SIZE], EepromError> {
        self.advance_eeprom_to(now);
        let kind = self.eeprom_kind()?;
        if let Some(pending) = self.pending_eeprom_write {
            return Err(EepromError::Busy {
                ready_at: pending.ready_at,
            });
        }
        let offset = usize::from(kind.normalize_hardware_block(block)) * EEPROM_BLOCK_SIZE;
        let mut data = [0; EEPROM_BLOCK_SIZE];
        self.save_mut("EEPROM read").read_into(offset, &mut data);
        self.save_operations.push(SaveOperationEvent {
            at: now,
            device: kind.save_type(),
            operation: SaveOperationKind::Read,
            offset: u32::try_from(offset).expect("EEPROM offset exceeds u32"),
            len: u32::try_from(EEPROM_BLOCK_SIZE).expect("EEPROM block size exceeds u32"),
        });
        Ok(data)
    }

    /// Latch one Joybus block and begin background programming. The backing
    /// store changes only when [`Self::advance_eeprom_to`] reaches the returned
    /// deadline. A write attempted while busy is rejected with the same
    /// deadline so the Joybus layer can return its public `0x80` status.
    pub fn start_eeprom_write(
        &mut self,
        now: Cycles,
        block: u8,
        data: [u8; EEPROM_BLOCK_SIZE],
    ) -> Result<Cycles, EepromError> {
        self.advance_eeprom_to(now);
        let kind = self.eeprom_kind()?;
        if let Some(pending) = self.pending_eeprom_write {
            return Err(EepromError::Busy {
                ready_at: pending.ready_at,
            });
        }
        let ready_at = now
            .checked_add(EEPROM_WRITE_CYCLES)
            .expect("EEPROM write deadline overflows guest cycle clock");
        self.pending_eeprom_write = Some(PendingEepromWrite {
            offset: usize::from(kind.normalize_hardware_block(block)) * EEPROM_BLOCK_SIZE,
            data,
            ready_at,
        });
        Ok(ready_at)
    }

    fn save_mut(&mut self, dir: &str) -> &mut dyn SaveStorage {
        self.save.as_deref_mut().unwrap_or_else(|| {
            panic!(
                "PiDma: a domain-2 SRAM {dir} DMA arrived \
                 but no save store is registered -- call PiDma::set_save(..) with the game's \
                 save-backing store before any save-domain DMA (see set_save's doc comment). \
                 This is a harness wiring bug, not something to silently route to the ROM image."
            )
        })
    }

    /// Decode PI SRAM addresses using only the address lines present on the
    /// discrete power-of-two device. Transfers may wrap once at the device
    /// boundary; a transfer longer than the whole part remains a loud fault.
    fn sram_decode(&mut self, direction: &str, offset: u32, len: usize) -> (usize, usize) {
        let device_len = self.save_mut(direction).len();
        assert!(
            len <= device_len,
            "PiDma: SRAM {direction} of {len:#x} bytes exceeds the whole {device_len:#x}-byte device"
        );
        let start = if device_len.is_power_of_two() {
            offset as usize & (device_len - 1)
        } else {
            offset as usize
        };
        (start, device_len)
    }

    /// Read `buf.len()` SRAM bytes at the device-relative `sram_offset`
    /// carried by [`PiDeviceAddress::SramOffset`] into `buf` as FLAT bytes -- the save chip is a
    /// plain byte buffer. Without a PI save device, Domain-2 Address-2
    /// is unpopulated on the cartridge bus and returns AD16 open-bus halfwords
    /// (`PI_DOM2_ADDR2_BASE + sram_offset`). The caller word-swizzles into rdram (see
    /// `osEPiStartDma_recomp`), exactly like a ROM DMA-in, because the guest
    /// reads the destination back via `MEM_BU` (`^3` byte-lane XOR, recomp.h)
    /// -- a flat rdram write would read back byte-swapped within each word.
    pub fn sram_read_into(&mut self, sram_offset: u32, buf: &mut [u8]) {
        if self.dom2_save_len().is_none() {
            fn64_diag::hit(fn64_diag::Kind::Unmodeled, "read.pi_open_bus.dom2_addr2");
            fill_open_bus_dma(PI_DOM2_ADDR2_BASE.wrapping_add(sram_offset), buf);
            return;
        }
        let (start, device_len) = self.sram_decode("read", sram_offset, buf.len());
        let first = buf.len().min(device_len - start);
        let (head, tail) = buf.split_at_mut(first);
        self.save_read_into(start, head);
        if !tail.is_empty() {
            self.save_read_into(0, tail);
        }
    }

    /// Write FLAT `data` bytes to the save chip at the device-relative
    /// `sram_offset` carried by [`PiDeviceAddress::SramOffset`]. Without a PI
    /// save device, Domain-2 Address-2 is unpopulated and writes are
    /// discarded cleanly. The caller un-swizzles rdram's native-word bytes
    /// back to flat save order first (see `osEPiStartDma_recomp`'s FromRdram
    /// arm).
    pub fn sram_write_from(&mut self, sram_offset: u32, data: &[u8]) {
        if self.dom2_save_len().is_none() {
            fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.pi_dom2_addr2_discard");
            return;
        }
        let (start, device_len) = self.sram_decode("write", sram_offset, data.len());
        let first = data.len().min(device_len - start);
        self.save_write_from(start, &data[..first]);
        if first < data.len() {
            self.save_write_from(0, &data[first..]);
        }
    }

    /// Protocol-neutral save read. EEPROM, FlashRAM, Controller Pak, and PI
    /// domain-2 SRAM all converge on the one installed backing store.
    pub fn save_read_into(&mut self, offset: usize, buf: &mut [u8]) {
        self.save_mut("read").read_into(offset, buf);
    }

    /// Protocol-neutral save write; see [`Self::save_read_into`].
    pub fn save_write_from(&mut self, offset: usize, data: &[u8]) {
        assert!(
            self.pending_eeprom_write.is_none(),
            "protocol-neutral save write cannot bypass a pending EEPROM programming operation"
        );
        self.save_mut("write").write_from(offset, data);
    }

    /// Protocol-neutral save erase, preserving the backing store's erased
    /// byte value and durability policy.
    pub fn save_erase(&mut self, offset: usize, len: usize) {
        assert!(
            self.pending_eeprom_write.is_none(),
            "protocol-neutral save erase cannot bypass a pending EEPROM programming operation"
        );
        self.save_mut("erase").erase(offset, len);
    }

    pub fn rom_len(&self) -> usize {
        self.rom.len()
    }

    /// Read raw ROM bytes directly, bypassing `start_dma`'s rdram-copy step
    /// -- for a caller (like `fn64-abi`'s shims) that only ever borrows a
    /// raw `rdram` pointer rather than owning an `Rdram` instance and so
    /// cannot call `start_dma` (which takes `&mut Rdram`). Same underlying
    /// `RomStorage::read_into` contract (loud panic on an out-of-range
    /// read, never a silent short-read).
    pub fn read_rom_bytes(&self, rom_offset: u32, buf: &mut [u8]) {
        self.rom.read_into(rom_offset, buf);
    }

    /// The bytes a ROM-to-RDRAM PI DMA of `buf.len()` bytes from `rom_offset`
    /// delivers: mask ROM where the cart populates the address, and AD16 open
    /// bus ([`fill_open_bus_dma`]) for every byte at or past the end of ROM.
    /// The cart does not fault an over-read, so a DMA that starts inside ROM
    /// and runs past its end completes with the open-bus tail.
    pub fn read_rom_dma_bytes(&self, rom_offset: u32, buf: &mut [u8]) {
        fill_open_bus_dma(0x1000_0000u32.wrapping_add(rom_offset), buf);
        let in_rom = self
            .rom
            .len()
            .saturating_sub(rom_offset as usize)
            .min(buf.len());
        if in_rom > 0 {
            self.rom.read_into(rom_offset, &mut buf[..in_rom]);
        }
    }

    /// `osEPiStartDma(handle, mb, direction)`'s core transfer, once the
    /// caller (`fn64-abi`'s shim) has decoded the `OSIoMesg`, formed the
    /// public `handle->baseAddress | devAddr`, and classified the supported
    /// Game Pak/SRAM physical spaces into an explicit device-relative address,
    /// and applied the handle timing to `DeviceFabric`'s raw PI registers.
    /// Keeping handle parsing above this storage primitive lets managed/raw
    /// EPI and programmed I/O share one authority without teaching the
    /// runtime core about guest C-struct layout.
    ///
    /// Copies `len` device bytes starting at `device` into `rdram` at
    /// `dram_addr`, matching real cartridge-domain PI DMA's actual effect --
    /// This primitive runs synchronously only after `DeviceFabric` reaches
    /// the scheduled deadline; callers must not use it as the public start
    /// operation.
    pub fn start_dma<M: DmaMemory + ?Sized>(
        &mut self,
        rdram: &mut M,
        direction: DmaDirection,
        dram_addr: RdramAddr,
        device: PiDeviceAddress,
        len: u32,
    ) -> DmaCompletion {
        self.try_start_dma(rdram, direction, dram_addr, device, len)
            .unwrap_or_else(|error| panic!("PiDma::start_dma: {error}"))
    }

    /// Typed counterpart to [`Self::start_dma`]. Device fabrics use this so
    /// a guest-visible PI rejection cannot escape as a host-language panic.
    pub fn try_start_dma<M: DmaMemory + ?Sized>(
        &mut self,
        rdram: &mut M,
        direction: DmaDirection,
        dram_addr: RdramAddr,
        device: PiDeviceAddress,
        len: u32,
    ) -> Result<DmaCompletion, PiDmaError> {
        self.try_start_dma_with_dom2_handler(
            Cycles::ZERO,
            rdram,
            direction,
            dram_addr,
            device,
            len,
            &mut DefaultSramDom2DmaHandler,
        )
    }

    /// Land the blocks of a cartridge-bus read that cover the bytes `fetched`.
    pub(crate) fn land_blocks<M: DmaMemory + ?Sized>(
        &mut self,
        rdram: &mut M,
        request: crate::device::PiDmaRequest,
        fetched: std::ops::Range<u32>,
    ) {
        let mut buf = vec![0u8; fetched.len()];
        match request.device {
            PiDeviceAddress::RomOffset(offset) => {
                self.read_rom_dma_bytes(offset + fetched.start, &mut buf);
            }
            PiDeviceAddress::Dom1Addr3Offset(offset) => {
                let bus = PI_DOM1_ADDR3_BASE.wrapping_add(offset);
                fill_open_bus_dma(bus.wrapping_add(fetched.start), &mut buf);
            }
            PiDeviceAddress::SramOffset(_) => {
                unreachable!("a save-domain transfer lands whole")
            }
        }
        let blocks = PiBlocks::new(request.dram_addr.offset(), request.len);
        self.latch_dma_tail(&buf);
        blocks.retain(&mut self.buffer, fetched.start, &buf);
        blocks.write_from(rdram, fetched.start, &buf);
    }

    /// Typed PI DMA transfer that consults `dom2_handler` for Domain-2
    /// Address-2 (`0x0800_0000`) transfers at the exact commit timestamp `at`,
    /// so mode-aware devices (such as FlashRAM) share one transfer authority
    /// across raw MMIO, managed EPI, and deferred completions.
    #[allow(clippy::too_many_arguments)]
    pub fn try_start_dma_with_dom2_handler<M: DmaMemory + ?Sized, H: PiDom2DmaHandler + ?Sized>(
        &mut self,
        at: Cycles,
        rdram: &mut M,
        direction: DmaDirection,
        dram_addr: RdramAddr,
        device: PiDeviceAddress,
        len: u32,
        dom2_handler: &mut H,
    ) -> Result<DmaCompletion, PiDmaError> {
        let blocks = || PiBlocks::new(dram_addr.offset(), len);
        match (direction, device) {
            // Cartridge-ROM read: big-endian ROM bytes swizzled into rdram's
            // native-word storage (dma_write_bytes does the swizzle).
            (DmaDirection::ToRdram, PiDeviceAddress::RomOffset(rom_offset)) => {
                let blocks = blocks();
                let mut buf = vec![0u8; blocks.fetched() as usize];
                self.read_rom_dma_bytes(rom_offset, &mut buf);
                self.latch_dma_tail(&buf);
                blocks.retain(&mut self.buffer, 0, &buf);
                blocks.write(rdram, &buf);
            }
            // Domain-2 Address-2 READ (device -> RDRAM): consult any installed
            // device-specific handler (e.g. FlashRAM mode sequencer) first,
            // falling back to flat SRAM storage.
            (DmaDirection::ToRdram, PiDeviceAddress::SramOffset(sram_offset)) => {
                if dom2_handler
                    .handle_dom2_dma(at, self, rdram, direction, dram_addr, sram_offset, len)
                    == PiDom2DmaHandling::DefaultSram
                {
                    let blocks = blocks();
                    let mut buf = vec![0u8; blocks.fetched() as usize];
                    self.sram_read_into(sram_offset, &mut buf);
                    self.latch_dma_tail(&buf);
                    blocks.retain(&mut self.buffer, 0, &buf);
                    blocks.write(rdram, &buf);
                }
            }
            // Domain-2 Address-2 WRITE (RDRAM -> device): consult any installed
            // device-specific handler first, falling back to flat SRAM storage.
            (DmaDirection::FromRdram, PiDeviceAddress::SramOffset(sram_offset)) => {
                if dom2_handler
                    .handle_dom2_dma(at, self, rdram, direction, dram_addr, sram_offset, len)
                    == PiDom2DmaHandling::DefaultSram
                {
                    let flat = PiRead::new(dram_addr.offset(), len).read(rdram, &mut self.buffer);
                    self.latch_dma_tail(&flat);
                    self.sram_write_from(sram_offset, &flat);
                }
            }
            (DmaDirection::FromRdram, PiDeviceAddress::RomOffset(_)) => {
                return Err(PiDmaError::ReadOnlyDevice { device });
            }
            (DmaDirection::ToRdram, PiDeviceAddress::Dom1Addr3Offset(offset)) => {
                let blocks = blocks();
                let mut buf = vec![0u8; blocks.fetched() as usize];
                fill_open_bus_dma(PI_DOM1_ADDR3_BASE.wrapping_add(offset), &mut buf);
                self.latch_dma_tail(&buf);
                blocks.retain(&mut self.buffer, 0, &buf);
                blocks.write(rdram, &buf);
            }
            (DmaDirection::FromRdram, PiDeviceAddress::Dom1Addr3Offset(_)) => {}
        }
        Ok(DmaCompletion {
            direction,
            dram_addr,
            device,
            len,
        })
    }
}

/// Outcome returned by [`PiDom2DmaHandler::handle_dom2_dma`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PiDom2DmaHandling {
    /// The handler executed the transfer directly; skip default flat SRAM I/O.
    Handled,
    /// Not handled by this controller; execute standard flat SRAM I/O.
    DefaultSram,
}

/// Optional PI Domain-2 Address-2 (`0x0800_0000..=0x0FFF_FFFF`) DMA controller
/// hook for mode-aware cartridge save hardware (such as FlashRAM).
pub trait PiDom2DmaHandler {
    #[allow(clippy::too_many_arguments)]
    fn handle_dom2_dma<R: RomStorage, M: DmaMemory + ?Sized>(
        &mut self,
        at: Cycles,
        pi_dma: &mut PiDma<R>,
        rdram: &mut M,
        direction: DmaDirection,
        dram_addr: RdramAddr,
        dom2_offset: u32,
        len: u32,
    ) -> PiDom2DmaHandling;
}

/// Default Domain-2 DMA handler that delegates every transfer to flat SRAM.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultSramDom2DmaHandler;

impl PiDom2DmaHandler for DefaultSramDom2DmaHandler {
    fn handle_dom2_dma<R: RomStorage, M: DmaMemory + ?Sized>(
        &mut self,
        _at: Cycles,
        _pi_dma: &mut PiDma<R>,
        _rdram: &mut M,
        _direction: DmaDirection,
        _dram_addr: RdramAddr,
        _dom2_offset: u32,
        _len: u32,
    ) -> PiDom2DmaHandling {
        PiDom2DmaHandling::DefaultSram
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rdram::Rdram;

    #[test]
    fn process_dma_memory_maps_lanes_and_reports_only_after_commit() {
        let mut storage = [0u8; 8];
        let base = storage.as_mut_ptr();
        let len = storage.len();
        let mut calls = Vec::new();
        {
            let mut committed = |channel, offset, len| {
                // SAFETY: the callback runs after the DMA write borrow ends. Both
                // accesses use the same pointer into the live test array.
                let bytes = unsafe { std::slice::from_raw_parts(base, 8) };
                assert_eq!(bytes, [0x12, 0x11, 0x10, 0, 0, 0, 0x14, 0x13]);
                calls.push((channel, offset, len));
            };
            // SAFETY: storage outlives memory and the callback reads only after commit.
            let mut memory = unsafe { ProcessDmaMemory::from_raw_parts(base, len, &mut committed) };
            memory.dma_write_bytes(DmaWriterChannel::Pi, 1, &[0x10, 0x11, 0x12, 0x13, 0x14]);
            assert_eq!(
                memory.dma_read_bytes_flat(1, 5),
                [0x10, 0x11, 0x12, 0x13, 0x14]
            );
        }
        assert_eq!(calls, [(DmaWriterChannel::Pi, 1, 5)]);
    }

    #[test]
    fn process_dma_memory_preflights_complete_ranges_before_access() {
        let mut storage = [0x5au8; 8];
        let mut calls = Vec::new();
        {
            let mut committed = |channel, offset, len| calls.push((channel, offset, len));
            let mut memory = unsafe {
                ProcessDmaMemory::from_raw_parts(
                    storage.as_mut_ptr(),
                    storage.len(),
                    &mut committed,
                )
            };
            let write = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                memory.dma_write_bytes(DmaWriterChannel::Sp, 7, &[1, 2]);
            }));
            assert!(write.is_err());
            let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                memory.dma_read_bytes_flat(usize::MAX, 2);
            }));
            assert!(read.is_err());
        }
        assert_eq!(storage, [0x5a; 8]);
        assert!(calls.is_empty());
    }

    #[test]
    #[should_panic(expected = "must cover complete native words")]
    fn process_dma_memory_rejects_partial_native_word_storage() {
        let mut storage = [0u8; 7];
        let mut committed = |_, _, _| {};
        let _ = unsafe {
            ProcessDmaMemory::from_raw_parts(storage.as_mut_ptr(), storage.len(), &mut committed)
        };
    }

    #[test]
    fn dma_to_rdram_reads_back_through_mem_accessors_unswapped() {
        // The big-endian cartridge word `DE AD BE EF` must read back through
        // the guest's own MEM_* accessors as the SAME word/bytes it was on the
        // cart -- that is the whole contract. rdram is native-endian-WORD
        // storage, so start_dma stores it byte-reversed (`EF BE AD DE`); the
        // test asserts the SEMANTIC outcome (what MEM_W/MEM_BU return), not the
        // raw storage bytes. A flat DMA copy (the OoT-Locale_Init-hanging bug)
        // would make MEM_W read `0xEFBEADDE` and MEM_BU(+2) read `0xAD`.
        let mut rom_bytes = vec![0u8; 0x100];
        rom_bytes[0x10..0x14].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let mut dma = PiDma::new(InMemoryRom::new(rom_bytes));
        let mut rdram = Rdram::new(64);

        let completion = dma.start_dma(
            &mut rdram,
            DmaDirection::ToRdram,
            RdramAddr::from_offset(0x20),
            PiDeviceAddress::RomOffset(0x10),
            4,
        );

        assert_eq!(completion.len, 4);
        // MEM_W reads the big-endian cart word back intact.
        assert_eq!(
            rdram.read_w(RdramAddr::from_offset(0x20)) as u32,
            0xDEAD_BEEF
        );
        // MEM_BU(base+k) returns cart byte k (0xDE,0xAD,0xBE,0xEF), NOT 3-k.
        assert_eq!(rdram.read_bu(RdramAddr::from_offset(0x20)), 0xDE);
        assert_eq!(rdram.read_bu(RdramAddr::from_offset(0x22)), 0xBE);
    }

    #[test]
    fn dma_wholly_past_rom_end_reads_open_bus_halfwords() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![0xAAu8; 0x100]));
        let mut rdram = Rdram::new(64);

        let completion = dma.start_dma(
            &mut rdram,
            DmaDirection::ToRdram,
            RdramAddr::from_offset(0x10),
            PiDeviceAddress::RomOffset(0x0100_1234),
            7,
        );

        assert_eq!(completion.len, 7);
        // Bus addresses 0x1100_1234, ..36, ..38, ..3A: each halfword reads
        // its own low 16 address bits; the odd length ends mid-halfword.
        let read: Vec<u8> = (0..7)
            .map(|k| rdram.read_bu(RdramAddr::from_offset(0x10 + k)))
            .collect();
        assert_eq!(read, [0x12, 0x34, 0x12, 0x36, 0x12, 0x38, 0x12]);
    }

    #[test]
    fn dom1_addr3_dma_reads_open_bus_and_discards_writes() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![0xAAu8; 0x100]));
        let mut rdram = Rdram::new(64);
        for k in 0..8 {
            rdram.write_bu(RdramAddr::from_offset(0x20 + k), 0x5A);
        }

        dma.start_dma(
            &mut rdram,
            DmaDirection::ToRdram,
            RdramAddr::from_offset(0x10),
            PiDeviceAddress::Dom1Addr3Offset(0x2f34_cc30),
            6,
        );
        // Bus 0x4F04_CC30, ..32, ..34: each halfword reads its own low bits.
        let read: Vec<u8> = (0..6)
            .map(|k| rdram.read_bu(RdramAddr::from_offset(0x10 + k)))
            .collect();
        assert_eq!(read, [0xcc, 0x30, 0xcc, 0x32, 0xcc, 0x34]);

        dma.start_dma(
            &mut rdram,
            DmaDirection::ToRdram,
            RdramAddr::from_offset(0x18),
            PiDeviceAddress::Dom1Addr3Offset(1),
            4,
        );
        let odd: Vec<u8> = (0..4)
            .map(|k| rdram.read_bu(RdramAddr::from_offset(0x18 + k)))
            .collect();
        assert_eq!(odd, [0x00, 0x00, 0x00, 0x02], "odd bus start reads aligned halfwords");

        let completion = dma.start_dma(
            &mut rdram,
            DmaDirection::FromRdram,
            RdramAddr::from_offset(0x20),
            PiDeviceAddress::Dom1Addr3Offset(0),
            8,
        );
        assert_eq!(completion.len, 8);
        assert!((0..8).all(|k| rdram.read_bu(RdramAddr::from_offset(0x20 + k)) == 0x5A));
    }

    #[test]
    fn dom1_addr3_dma_above_2gib_reads_open_bus_and_discards_writes() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![0xAAu8; 0x100]));
        let mut rdram = Rdram::new(64);
        for (bus, expected) in [
            (0x8000_0000u32, [0x00, 0x00, 0x00, 0x02]),
            (0xcf04_dc30, [0xdc, 0x30, 0xdc, 0x32]),
            (0xffff_fffe, [0xff, 0xfe, 0x00, 0x00]),
        ] {
            let device = PiDeviceAddress::Dom1Addr3Offset(bus - PI_DOM1_ADDR3_BASE);
            let ram = RdramAddr::from_offset(0x10);
            dma.start_dma(&mut rdram, DmaDirection::ToRdram, ram, device, 4);
            let read: Vec<u8> = (0..4)
                .map(|k| rdram.read_bu(RdramAddr::from_offset(0x10 + k)))
                .collect();
            assert_eq!(read, expected, "bus {bus:#010x}");

            let completion = dma.start_dma(&mut rdram, DmaDirection::FromRdram, ram, device, 4);
            assert_eq!(completion.len, 4);
            let kept: Vec<u8> = (0..4)
                .map(|k| rdram.read_bu(RdramAddr::from_offset(0x10 + k)))
                .collect();
            assert_eq!(kept, expected, "a discarded write leaves RDRAM alone");
        }
    }

    #[test]
    fn dma_straddling_rom_end_reads_rom_then_open_bus() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![0xAAu8; 0x100]));
        let mut rdram = Rdram::new(64);
        let completion = dma.start_dma(
            &mut rdram,
            DmaDirection::ToRdram,
            RdramAddr::from_offset(0),
            PiDeviceAddress::RomOffset(0xFC),
            8,
        );

        assert_eq!(completion.len, 8);
        // ROM 0xFC..0x100, then bus 0x1000_0100 and 0x1000_0102.
        let read: Vec<u8> = (0..8)
            .map(|k| rdram.read_bu(RdramAddr::from_offset(k)))
            .collect();
        assert_eq!(read, [0xAA, 0xAA, 0xAA, 0xAA, 0x01, 0x00, 0x01, 0x02]);

        let mut direct = [0u8; 8];
        dma.read_rom_dma_bytes(0xFC, &mut direct);
        assert_eq!(direct.as_slice(), read.as_slice());
    }

    #[test]
    #[should_panic(expected = "exceeds ROM length")]
    fn programmed_rom_read_straddling_rom_end_still_traps() {
        let dma = PiDma::new(InMemoryRom::new(vec![0xAAu8; 0x100]));
        let mut buf = [0u8; 8];
        dma.read_rom_bytes(0xFC, &mut buf);
    }

    #[test]
    fn dma_to_rdram_handles_non_word_aligned_length() {
        // OoT's DmaMgr_DmaRomToRam issues sub-word-length DMAs (e.g. len=0x86);
        // the per-byte swizzle must place EVERY byte on its correct MEM_BU lane,
        // including the trailing partial word. A word-chunk-only loop (the old
        // code) would panic on the alignment assert or drop the tail bytes.
        let mut rom_bytes = vec![0u8; 0x100];
        // 6 distinguishable bytes at ROM 0x10 (1.5 words -- crosses a word edge).
        let src = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
        rom_bytes[0x10..0x16].copy_from_slice(&src);
        let mut dma = PiDma::new(InMemoryRom::new(rom_bytes));
        let mut rdram = Rdram::new(64);

        dma.start_dma(
            &mut rdram,
            DmaDirection::ToRdram,
            RdramAddr::from_offset(0x20),
            PiDeviceAddress::RomOffset(0x10),
            6, // NON-word-aligned length
        );

        // The guest reads each byte via MEM_BU(base+k); every one must recover
        // the original cart byte k, including the two tail bytes (k=4,5).
        for (k, &b) in src.iter().enumerate() {
            assert_eq!(
                rdram.read_bu(RdramAddr::from_offset(0x20 + k as u32)),
                b,
                "MEM_BU(base+{k}) should recover cart byte {b:#x}"
            );
        }
    }

    #[test]
    #[should_panic(expected = "exceeds ROM length")]
    fn out_of_range_read_panics_loudly_not_silently_truncated() {
        let rom = InMemoryRom::new(vec![0u8; 0x10]);
        let mut buf = [0u8; 4];
        rom.read_into(0x20, &mut buf);
    }

    use crate::save::{InMemorySaveStorage, SaveType};

    #[test]
    fn eeprom_write_commits_at_exact_typed_deadline_and_rejects_overlap() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![]));
        dma.set_save(Box::new(InMemorySaveStorage::for_device(
            SaveType::Eeprom4k,
        )));
        let start = Cycles::new(10);
        let first = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let deadline = dma.start_eeprom_write(start, 3, first).unwrap();
        assert_eq!(deadline, start.checked_add(EEPROM_WRITE_CYCLES).unwrap());
        assert_eq!(
            dma.eeprom_status(start),
            Some(EepromStatus {
                kind: EepromKind::Eeprom4k,
                busy: true,
            })
        );

        let second = [0xA5; EEPROM_BLOCK_SIZE];
        assert_eq!(
            dma.start_eeprom_write(Cycles::new(deadline.get() - 1), 4, second),
            Err(EepromError::Busy { ready_at: deadline })
        );
        let bypass = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dma.save_write_from(0, &[0]);
        }))
        .expect_err("protocol-neutral write must not bypass EEPROM busy state");
        let bypass_message = bypass
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| bypass.downcast_ref::<&str>().copied())
            .unwrap();
        assert!(bypass_message.contains("cannot bypass a pending EEPROM"));
        let replacement = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dma.set_save(Box::new(InMemorySaveStorage::for_device(
                SaveType::Eeprom4k,
            )));
        }))
        .expect_err("save replacement must not discard EEPROM busy state");
        let replacement_message = replacement
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| replacement.downcast_ref::<&str>().copied())
            .unwrap();
        assert!(replacement_message.contains("while an EEPROM write is pending"));
        let mut physical = [0; EEPROM_BLOCK_SIZE];
        dma.save_read_into(3 * EEPROM_BLOCK_SIZE, &mut physical);
        assert_eq!(physical, [0xFF; EEPROM_BLOCK_SIZE]);

        dma.advance_eeprom_to(Cycles::new(deadline.get() - 1));
        dma.save_read_into(3 * EEPROM_BLOCK_SIZE, &mut physical);
        assert_eq!(physical, [0xFF; EEPROM_BLOCK_SIZE]);
        assert!(dma.save_operations().is_empty());
        dma.advance_eeprom_to(deadline);
        dma.save_read_into(3 * EEPROM_BLOCK_SIZE, &mut physical);
        assert_eq!(physical, first);
        assert_eq!(dma.eeprom_busy_until(deadline), None);
        assert_eq!(
            dma.save_operations(),
            &[SaveOperationEvent {
                at: deadline,
                device: SaveType::Eeprom4k,
                operation: SaveOperationKind::Write,
                offset: 3 * EEPROM_BLOCK_SIZE as u32,
                len: EEPROM_BLOCK_SIZE as u32,
            }]
        );
    }

    #[test]
    fn physical_4k_eeprom_ignores_top_two_block_address_bits() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![]));
        dma.set_save(Box::new(InMemorySaveStorage::for_device(
            SaveType::Eeprom4k,
        )));
        let data = [0x5A; EEPROM_BLOCK_SIZE];
        let deadline = dma.start_eeprom_write(Cycles::ZERO, 0xC2, data).unwrap();
        dma.advance_eeprom_to(deadline);
        assert_eq!(dma.eeprom_read_block(deadline, 0x02).unwrap(), data);
        assert_eq!(
            dma.save_operations(),
            &[
                SaveOperationEvent {
                    at: deadline,
                    device: SaveType::Eeprom4k,
                    operation: SaveOperationKind::Write,
                    offset: 2 * EEPROM_BLOCK_SIZE as u32,
                    len: EEPROM_BLOCK_SIZE as u32,
                },
                SaveOperationEvent {
                    at: deadline,
                    device: SaveType::Eeprom4k,
                    operation: SaveOperationKind::Read,
                    offset: 2 * EEPROM_BLOCK_SIZE as u32,
                    len: EEPROM_BLOCK_SIZE as u32,
                },
            ]
        );
    }

    #[test]
    fn replacing_an_idle_save_store_preserves_append_only_release_history() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![]));
        dma.set_save(Box::new(InMemorySaveStorage::for_device(
            SaveType::Eeprom4k,
        )));
        let first_deadline = dma
            .start_eeprom_write(Cycles::new(7), 1, [0x3c; EEPROM_BLOCK_SIZE])
            .unwrap();
        dma.advance_eeprom_to(first_deadline);

        dma.set_save(Box::new(InMemorySaveStorage::for_device(
            SaveType::Eeprom16k,
        )));
        let second_deadline = dma
            .start_eeprom_write(first_deadline, 2, [0xa5; EEPROM_BLOCK_SIZE])
            .unwrap();
        dma.advance_eeprom_to(second_deadline);

        assert_eq!(
            dma.save_operations(),
            &[
                SaveOperationEvent {
                    at: first_deadline,
                    device: SaveType::Eeprom4k,
                    operation: SaveOperationKind::Write,
                    offset: EEPROM_BLOCK_SIZE as u32,
                    len: EEPROM_BLOCK_SIZE as u32,
                },
                SaveOperationEvent {
                    at: second_deadline,
                    device: SaveType::Eeprom16k,
                    operation: SaveOperationKind::Write,
                    offset: 2 * EEPROM_BLOCK_SIZE as u32,
                    len: EEPROM_BLOCK_SIZE as u32,
                },
            ]
        );
    }

    #[test]
    fn sram_dma_round_trips_through_rdram_with_correct_byte_order() {
        // Write a known pattern to SRAM via a FromRdram (save-write) DMA, then
        // read it back via a ToRdram (save-read) DMA and assert the bytes come
        // back through the guest's MEM_BU/MEM_W accessors in the SAME order --
        // that is the whole contract. The SRAM chip holds FLAT bytes; rdram
        // stores them word-swizzled (native-word), and the swizzle must cancel
        // on the round trip.
        let mut dma = PiDma::new(InMemoryRom::new(vec![0u8; 0x100]));
        dma.set_save(Box::new(InMemorySaveStorage::for_device(
            SaveType::SramBanked,
        )));
        let mut rdram = Rdram::new(0x1000);

        // Guest lays out 8 distinct bytes in rdram at 0x40 the normal way
        // (byte k via MEM_BU write), then DMAs them OUT to SRAM offset 0x10.
        let src = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        for (k, &b) in src.iter().enumerate() {
            rdram.write_bu(RdramAddr::from_offset(0x40 + k as u32), b);
        }
        dma.start_dma(
            &mut rdram,
            DmaDirection::FromRdram,
            RdramAddr::from_offset(0x40),
            PiDeviceAddress::SramOffset(0x10),
            8,
        );

        // Zero a DIFFERENT rdram region, DMA the save back IN there, and read
        // it via MEM_BU -- must match the original per-byte order exactly.
        dma.start_dma(
            &mut rdram,
            DmaDirection::ToRdram,
            RdramAddr::from_offset(0x80),
            PiDeviceAddress::SramOffset(0x10),
            8,
        );
        for (k, &b) in src.iter().enumerate() {
            assert_eq!(
                rdram.read_bu(RdramAddr::from_offset(0x80 + k as u32)),
                b,
                "SRAM round-trip byte {k} mismatched -- swizzle didn't cancel"
            );
        }
        // And MEM_W over the first word reads the guest's own word intact.
        assert_eq!(
            rdram.read_w(RdramAddr::from_offset(0x80)) as u32,
            rdram.read_w(RdramAddr::from_offset(0x40)) as u32
        );
    }

    #[test]
    fn sram_dma_reads_save_store_not_rom() {
        // A typed SRAM transfer must NOT read the ROM image. Fill ROM and SRAM
        // with distinguishable patterns; a typed SRAM transfer at offset zero must
        // deliver the SRAM byte, never the ROM byte at offset 0.
        let mut rom_bytes = vec![0u8; 0x100];
        rom_bytes[0] = 0xAA; // ROM byte at offset 0
        let mut dma = PiDma::new(InMemoryRom::new(rom_bytes));
        let mut save = InMemorySaveStorage::for_device(SaveType::SramBanked);
        save.write_from(0, &[0xC1, 0xC2, 0xC3, 0xC4]);
        dma.set_save(Box::new(save));
        let mut rdram = Rdram::new(0x1000);

        dma.start_dma(
            &mut rdram,
            DmaDirection::ToRdram,
            RdramAddr::from_offset(0x40),
            PiDeviceAddress::SramOffset(0),
            4,
        );
        // MEM_BU(0x40) is the FIRST SRAM byte (0xC1), not the ROM byte (0xAA).
        assert_eq!(rdram.read_bu(RdramAddr::from_offset(0x40)), 0xC1);
        assert_ne!(rdram.read_bu(RdramAddr::from_offset(0x40)), 0xAA);
    }

    #[test]
    fn sram_read_wraps_at_the_power_of_two_device_boundary() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![0u8; 0x10]));
        let mut save = InMemorySaveStorage::new(0x100);
        save.write_from(0, &[0xA1, 0xA2, 0xA3, 0xA4]);
        save.write_from(0xFC, &[0xB1, 0xB2, 0xB3, 0xB4]);
        dma.set_save(Box::new(save));

        let mut buf = [0u8; 8];
        dma.sram_read_into(0xFC, &mut buf);
        assert_eq!(buf, [0xB1, 0xB2, 0xB3, 0xB4, 0xA1, 0xA2, 0xA3, 0xA4]);
    }

    #[test]
    fn sram_write_wraps_at_the_power_of_two_device_boundary() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![0u8; 0x10]));
        dma.set_save(Box::new(InMemorySaveStorage::new(0x100)));

        dma.sram_write_from(0xFE, &[0x71, 0x72, 0x73, 0x74]);
        let mut tail = [0u8; 2];
        dma.save_read_into(0xFE, &mut tail);
        assert_eq!(tail, [0x71, 0x72]);
        let mut head = [0u8; 2];
        dma.save_read_into(0, &mut head);
        assert_eq!(head, [0x73, 0x74]);
    }

    #[test]
    fn sram_offset_masks_to_the_available_address_lines() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![0u8; 0x10]));
        let mut save = InMemorySaveStorage::new(0x100);
        save.write_from(4, &[0xEE]);
        dma.set_save(Box::new(save));

        let mut buf = [0u8; 1];
        dma.sram_read_into(0x104, &mut buf);
        assert_eq!(buf, [0xEE]);
    }

    #[test]
    #[should_panic(expected = "exceeds the whole")]
    fn sram_transfer_longer_than_the_device_traps_loudly() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![0u8; 0x10]));
        dma.set_save(Box::new(InMemorySaveStorage::new(0x100)));
        let mut buf = [0u8; 0x101];
        dma.sram_read_into(0, &mut buf);
    }

    #[test]
    fn cartridge_write_is_a_typed_device_error() {
        let mut dma = PiDma::new(InMemoryRom::new(vec![0u8; 0x100]));
        let mut rdram = Rdram::new(0x100);
        assert_eq!(
            dma.try_start_dma(
                &mut rdram,
                DmaDirection::FromRdram,
                RdramAddr::from_offset(0x20),
                PiDeviceAddress::RomOffset(0x10),
                4,
            ),
            Err(PiDmaError::ReadOnlyDevice {
                device: PiDeviceAddress::RomOffset(0x10)
            })
        );
    }

    #[test]
    fn dom2_dma_without_registered_save_returns_open_bus_and_discards_writes() {
        let mut rom_bytes = vec![0xAA; 0x100];
        rom_bytes[0..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let mut dma = PiDma::new(InMemoryRom::new(rom_bytes));
        let mut rdram = Rdram::new(0x1000);

        // Read DMA from unpopulated Domain-2 Address-2 (0x0800_0020) delivers
        // AD16 open-bus halfwords (0x0020, 0x0022), never ROM bytes and never a panic.
        let completion = dma
            .try_start_dma(
                &mut rdram,
                DmaDirection::ToRdram,
                RdramAddr::from_offset(0x40),
                PiDeviceAddress::SramOffset(0x20),
                4,
            )
            .expect("unpopulated Domain-2 read DMA must complete");
        assert_eq!(completion.len, 4);
        assert_eq!(rdram.read_w(RdramAddr::from_offset(0x40)), 0x0020_0022);

        // Write DMA to unpopulated Domain-2 Address-2 discards cleanly.
        rdram.write_w(RdramAddr::from_offset(0x80), 0x1234_5678);
        let write_completion = dma
            .try_start_dma(
                &mut rdram,
                DmaDirection::FromRdram,
                RdramAddr::from_offset(0x80),
                PiDeviceAddress::SramOffset(0x20),
                4,
            )
            .expect("unpopulated Domain-2 write DMA must discard cleanly");
        assert_eq!(write_completion.len, 4);
        assert!(dma.save_operations().is_empty());

        // Subsequent read still observes open-bus (write was discarded, not stored).
        let mut buf = [0u8; 4];
        dma.sram_read_into(0x20, &mut buf);
        assert_eq!(buf, [0x00, 0x20, 0x00, 0x22]);
    }
}
