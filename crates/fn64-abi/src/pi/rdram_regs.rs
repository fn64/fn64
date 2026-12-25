//! Rambus RDRAM chip configuration registers (`0x03F0_0000..=0x03FF_FFFF`).
//!
//! Clean-room hardware reference: public N64brew Memory Map (`0x03F0_0000`
//! per-chip RDRAM registers, `0x03F8_0000` broadcast write window) and ISC ares
//! (`ares/n64/rdram/rdram.cpp`, `ares/n64/rdram/io.cpp`).
//!
//! Retail boot code and memory-sizing routines probe and reconfigure these
//! registers directly via KSEG0/KSEG1 word loads and stores after IPL3 has
//! brought up the 4x 2 MiB (8 MiB Expansion Pak) RDRAM chips.

/// Physical address bounds of the RDRAM chip configuration register space.
pub(crate) const RDRAM_REG_PHYSICAL_START: u32 = 0x03F0_0000;
pub(crate) const RDRAM_REG_PHYSICAL_END: u32 = 0x03FF_FFFF;

const RDRAM_CHIP_COUNT: usize = 4;
const RDRAM_DEVICE_TYPE_18MBIT: u32 = 0xB419_0010;
const RDRAM_MANUFACTURER_NEC: u32 = 0x0000_0500;
/// Post-IPL3 Delay value (`WriteDelay = 1` within `RDRAM_DELAY_WRITE_MASK` so
/// direct CPU register writes land and survive round-trips).
const RDRAM_DELAY_POST_IPL3: u32 = 0x2838_1808;
const RDRAM_DELAY_READ_FIXED_BITS: u32 = (3 << 24) | (3 << 16) | (2 << 8) | 3;
const RDRAM_DELAY_WRITE_MASK: u32 = 0x3838_1838;
/// Post-IPL3 Mode value with `Enable` (bit 25) active.
const RDRAM_MODE_POST_IPL3: u32 = 0x0E00_0000;
const RDRAM_MODE_READ_XOR_MASK: u32 = 0xC0C0_C0C0;
const RDRAM_MODE_ENABLE_BIT: u32 = 1 << 25;

/// Target chip selector decoded from a physical RDRAM register address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RdramChipTarget {
    /// Address in `0x03F0_0000..=0x03F7_FFFF`: chip select bits `[18:10]`.
    Selected(u16),
    /// Address in `0x03F8_0000..=0x03FF_FFFF`: writes broadcast to all chips,
    /// reads return zero.
    Broadcast,
}

/// Specific RDRAM register addressed within a 1 KiB per-chip slot (`addr & 0x3FF`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RdramChipRegister {
    DeviceType,
    DeviceId,
    Delay,
    Mode,
    RefreshInterval,
    RefreshRow,
    RasInterval,
    MinInterval,
    AddressSelect,
    DeviceManufacturer,
    Reserved,
    Row,
}

/// Validated physical address inside `0x03F0_0000..=0x03FF_FFFF`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RdramChipAddress {
    pub(crate) target: RdramChipTarget,
    pub(crate) register: RdramChipRegister,
}

impl RdramChipAddress {
    /// Decode a canonical KSEG0/KSEG1 virtual address inside the RDRAM chip
    /// register window (`0x03F0_0000..=0x03FF_FFFF`).
    pub(crate) fn from_direct_kseg(vaddr: u64) -> Option<Self> {
        super::canonical_direct_physical(vaddr).and_then(Self::from_physical)
    }

    pub(crate) fn from_physical(physical: u32) -> Option<Self> {
        if !(RDRAM_REG_PHYSICAL_START..=RDRAM_REG_PHYSICAL_END).contains(&physical) {
            return None;
        }
        let target = if (physical >> 19) & 1 != 0 {
            RdramChipTarget::Broadcast
        } else {
            RdramChipTarget::Selected(((physical >> 10) & 0x1FF) as u16)
        };
        let offset = physical & 0x3FF;
        let register = if offset >= 0x200 {
            RdramChipRegister::Row
        } else {
            match (offset >> 2) & 0x0F {
                0 => RdramChipRegister::DeviceType,
                1 => RdramChipRegister::DeviceId,
                2 => RdramChipRegister::Delay,
                3 => RdramChipRegister::Mode,
                4 => RdramChipRegister::RefreshInterval,
                5 => RdramChipRegister::RefreshRow,
                6 => RdramChipRegister::RasInterval,
                7 => RdramChipRegister::MinInterval,
                8 => RdramChipRegister::AddressSelect,
                9 => RdramChipRegister::DeviceManufacturer,
                _ => RdramChipRegister::Reserved,
            }
        };
        Some(Self { target, register })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RdramChip {
    device_type: u32,
    device_id_reg: u32,
    device_id: u16,
    delay: u32,
    mode: u32,
    refresh_interval: u32,
    refresh_row: u32,
    ras_interval: u32,
    min_interval: u32,
    address_select: u32,
    device_manufacturer: u32,
    row: u32,
}

impl RdramChip {
    fn post_ipl3(chip_index: usize) -> Self {
        let device_id = (chip_index * 2) as u16;
        let device_id_reg = u32::from(device_id & 0x3F) << 26;
        Self {
            device_type: RDRAM_DEVICE_TYPE_18MBIT,
            device_id_reg,
            device_id,
            delay: RDRAM_DELAY_POST_IPL3,
            mode: RDRAM_MODE_POST_IPL3,
            refresh_interval: 0,
            refresh_row: 0,
            ras_interval: 0x101c_0a04,
            min_interval: 0,
            address_select: 0,
            device_manufacturer: RDRAM_MANUFACTURER_NEC,
            row: 0,
        }
    }

    fn enabled(&self) -> bool {
        self.mode & RDRAM_MODE_ENABLE_BIT != 0
    }

    fn decode_device_id(value: u32) -> u16 {
        (((value >> 26) & 0x3F)
            | (((value >> 23) & 1) << 6)
            | (((value >> 8) & 0xFF) << 7)
            | (((value >> 7) & 1) << 15)) as u16
    }

    fn read_register(&self, register: RdramChipRegister) -> u32 {
        if register == RdramChipRegister::Row {
            return self.row;
        }
        if !self.enabled() {
            return 0;
        }
        match register {
            RdramChipRegister::DeviceType => self.device_type,
            RdramChipRegister::DeviceId => self.device_id_reg,
            RdramChipRegister::Delay => self.delay | RDRAM_DELAY_READ_FIXED_BITS,
            RdramChipRegister::Mode => self.mode ^ RDRAM_MODE_READ_XOR_MASK,
            RdramChipRegister::RefreshInterval => self.refresh_interval,
            RdramChipRegister::RefreshRow => self.refresh_row,
            RdramChipRegister::RasInterval => self.ras_interval,
            RdramChipRegister::MinInterval => self.min_interval,
            RdramChipRegister::AddressSelect => self.address_select,
            RdramChipRegister::DeviceManufacturer => self.device_manufacturer,
            RdramChipRegister::Reserved => 0,
            RdramChipRegister::Row => self.row,
        }
    }

    fn write_register(&mut self, register: RdramChipRegister, value: u32) {
        match register {
            RdramChipRegister::DeviceType
            | RdramChipRegister::DeviceManufacturer
            | RdramChipRegister::Reserved => {}
            RdramChipRegister::DeviceId => {
                self.device_id_reg = value;
                self.device_id = Self::decode_device_id(value);
            }
            RdramChipRegister::Delay => {
                self.delay = value & RDRAM_DELAY_WRITE_MASK;
            }
            RdramChipRegister::Mode => {
                self.mode = value;
            }
            RdramChipRegister::RefreshInterval => self.refresh_interval = value,
            RdramChipRegister::RefreshRow => self.refresh_row = value,
            RdramChipRegister::RasInterval => self.ras_interval = value,
            RdramChipRegister::MinInterval => self.min_interval = value,
            RdramChipRegister::AddressSelect => self.address_select = value,
            RdramChipRegister::Row => self.row = value,
        }
    }
}

/// Owned evidence snapshot of one Rambus RDRAM chip's guest-observable registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdramChipEvidenceSnapshot {
    pub device_type: u32,
    pub device_id_reg: u32,
    pub device_id: u16,
    pub delay: u32,
    pub mode: u32,
    pub refresh_interval: u32,
    pub refresh_row: u32,
    pub ras_interval: u32,
    pub min_interval: u32,
    pub address_select: u32,
    pub device_manufacturer: u32,
    pub row: u32,
}

/// Owned evidence snapshot of all four RDRAM chips (`0x03F0_0000..=0x03FF_FFFF`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdramChipRegisterFileEvidenceSnapshot {
    pub chips: [RdramChipEvidenceSnapshot; RDRAM_CHIP_COUNT],
}

/// Register bank for the 4x 2 MiB (8 MiB Expansion Pak) RDRAM chips.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RdramChipRegisterFile {
    chips: [RdramChip; RDRAM_CHIP_COUNT],
}

fn64_runtime::state_struct!(RdramChip {
    device_type,
    device_id_reg,
    device_id,
    delay,
    mode,
    refresh_interval,
    refresh_row,
    ras_interval,
    min_interval,
    address_select,
    device_manufacturer,
    row,
});
fn64_runtime::state_struct!(RdramChipRegisterFile { chips });

impl Default for RdramChipRegisterFile {
    fn default() -> Self {
        Self::post_ipl3_8mib()
    }
}

impl RdramChipRegisterFile {
    pub(crate) fn post_ipl3_8mib() -> Self {
        Self {
            chips: std::array::from_fn(RdramChip::post_ipl3),
        }
    }

    pub(crate) fn evidence_snapshot(&self) -> RdramChipRegisterFileEvidenceSnapshot {
        RdramChipRegisterFileEvidenceSnapshot {
            chips: self.chips.map(|chip| RdramChipEvidenceSnapshot {
                device_type: chip.device_type,
                device_id_reg: chip.device_id_reg,
                device_id: chip.device_id,
                delay: chip.delay,
                mode: chip.mode,
                refresh_interval: chip.refresh_interval,
                refresh_row: chip.refresh_row,
                ras_interval: chip.ras_interval,
                min_interval: chip.min_interval,
                address_select: chip.address_select,
                device_manufacturer: chip.device_manufacturer,
                row: chip.row,
            }),
        }
    }

    fn select_chip_index(&self, select: u16) -> Option<usize> {
        let mut seen_disabled = false;
        for (index, chip) in self.chips.iter().enumerate() {
            let matched = (chip.device_id & !1) == (select & !1);
            if chip.enabled() {
                if matched {
                    return Some(index);
                }
            } else if !seen_disabled {
                seen_disabled = true;
                if matched {
                    return Some(index);
                }
            }
        }
        None
    }

    pub(crate) fn read_word(&self, address: RdramChipAddress) -> u32 {
        let RdramChipTarget::Selected(select) = address.target else {
            return 0;
        };
        let Some(index) = self.select_chip_index(select) else {
            return 0;
        };
        self.chips[index].read_register(address.register)
    }

    pub(crate) fn write_word(&mut self, address: RdramChipAddress, value: u32) {
        match address.target {
            RdramChipTarget::Broadcast => {
                for chip in &mut self.chips {
                    chip.write_register(address.register, value);
                }
            }
            RdramChipTarget::Selected(select) => {
                if let Some(index) = self.select_chip_index(select) {
                    self.chips[index].write_register(address.register, value);
                }
            }
        }
    }
}
