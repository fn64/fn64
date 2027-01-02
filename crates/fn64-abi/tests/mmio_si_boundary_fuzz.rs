//! Property-based MMIO, Joybus/PIF, Accessory, EEPROM, Flash, and Save-State
//! boundary fuzzing through `fn64-abi`'s live guest-facing entrypoints.
//!
//! Runs randomized guest operations inside a real `boot_thread0` coroutine so
//! `guest_boundary` reports any panic inside `extern "C"` shims as a typed
//! `GuestCrashReport` instead of aborting the process.
//!
//! A renderer refusal reaches the guest directly, without a panic. Traps
//! caught by the shim still require an exact known-pending signature from
//! `a323d7a2e` (HW-2b). A host unwind reaches proptest and fails the case.

use std::cell::RefCell;
use std::collections::VecDeque;

#[cfg(feature = "recomp-rs")]
use fn64_abi::save_state;
use fn64_abi::{
    boot_thread0, configure_tv_type, fn64_c_backedge, fn64_c_mmio_read_w, fn64_c_mmio_write_w,
    install_crash_panic_hook, insert_transfer_pak_cartridge, load_rom, set_cartridge_save,
    set_controller_pak_bank_count, set_controller_port_state, set_render_backend, sim_time,
    teardown_and_reset_session, try_advance_virtual_time, try_run_one_step, CartridgeSaveType,
    GuestCrashReport, RecompContext,
};
use fn64_render::{RenderBackend, RenderConfig};
use fn64_render_reference::ReferenceBackend;
use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
use fn64_runtime::{
    ControllerPakBankCount, InMemorySaveStorage, PortState, RdramAddr, RdramPtr, TvType,
};
use proptest::prelude::*;

const ROM_LEN: usize = 0x10_000;
const SI_BUF_OFFSET: u32 = 0x0000_2000;
/// Exact `C_LANE_BACKEDGE_CHECKPOINT_THRESHOLD` so each guest action yields
/// back to the host via `Yield::InstructionCheckpoint` while staying runnable.
const BACKEDGE_YIELD_ITERS: u32 = 4096;

/// Known-pending `fn64-abi` raw MMIO panics on `a323d7a2e` (tracked for HW-2b).
/// Every entry names an exact known message signature (no broad catch-all
/// prefixes); remove each entry as HW-2b lands its fix so regressions fail CI.
const KNOWN_PENDING_ABI_MMIO_PANICS: &[&str] = &[
    // MmioSpace fallback panics on MI_VERSION (0xA430_0004), RI_* (0xA470_0000..=0xA470_001C), etc.
    "MmioSpace::read_w: unmodeled hardware register ",
    "MmioSpace::write_w: unmodeled hardware register ",
    // `crates/fn64-abi/src/pi/mmio.rs:1548,1568,1591,1658`
    "raw PI DMA RDRAM range ends at ",
    // `crates/fn64-abi/src/pi/mmio.rs:1582` (exact `DeviceFault` variants from raw MMIO writes)
    "raw MMIO write failed: unmodeled MMIO write at ",
    "raw MMIO write failed: PI CART address ",
    "raw MMIO write failed: AI_DACRATE transition ",
    "raw MMIO write failed: AI_BITRATE transition ",
    "raw MMIO write failed: AI DMA start while both FIFO slots are occupied",
    "raw MMIO write failed: SP DMA start while active and pending slots are full",
    "raw MMIO write failed: SP DMA DRAM addressing overflows the 24-bit physical domain",
    "raw MMIO write failed: PI encoded DMA length ",
    "raw MMIO write failed: PI device-relative range ",
    "raw MMIO write failed: invalid stalled DPC continuation: ",
    "raw MMIO write failed: invalid Rdram DPC command range ",
    "raw MMIO write failed: invalid Dmem DPC command range ",
    "raw MMIO write failed: graphics task start while DP is busy",
    "raw MMIO write failed: RSP task start while SP is busy",
    // `crates/fn64-abi/src/task_dispatch/rsp_commit/scheduled.rs:344`
    // (random RDRAM/DMEM bytes fed to DPC_END hitting an undocumented raw RDP opcode)
    "dispatch_raw_rdp: backend 'rdp-full-sync-site-count' failed: raw RDP opcode ",
    // `crates/fn64-abi/src/pi/timing.rs:491` (direct PIF RAM write unsupported control byte)
    "failed: unsupported PIF control byte ",
    // `crates/fn64-abi/src/pi/timing.rs:976` (unsupported PIF control byte on advance)
    "device advance failed: unsupported PIF control byte ",
    // `crates/fn64-runtime/src/rdram.rs:332` (SI RD64B / SP DMA into unpopulated RDRAM >= 8 MiB)
    "write_u8: logical RDRAM range ",
    "read_u8: logical RDRAM range ",
];

/// Known-pending `fn64-abi` FlashRAM panics. Empty since HW-2b/HW-2c: an
/// undocumented CIR command is a typed decode rejection, so any panic fails.
const KNOWN_PENDING_ABI_FLASH_PANICS: &[&str] = &[];

/// Known-pending `fn64-abi` Joybus/PIF/Accessory panics on `a323d7a2e` (tracked for HW-2b).
const KNOWN_PENDING_ABI_JOYBUS_PANICS: &[&str] = &[
    // `crates/fn64-abi/src/pi/timing.rs:976` (PIF control byte outside 0x00/0x01/0x02)
    "device advance failed: unsupported PIF control byte ",
    // `crates/fn64-abi/src/si/mod.rs:245,251` (malformed PIF header/overrun)
    "SI PIF command header at ",
    "SI PIF command at ",
    // `crates/fn64-abi/src/si/mod.rs:765` (Controller Pak 0x8000+ nonuniform write)
    "validated Controller Pak block address was rejected",
];

fn check_mmio_error(report: &GuestCrashReport, context: &str) -> Result<(), TestCaseError> {
    // Only a returned backend Err sets last_render_error. A decoder panic
    // instead names the enclosing C shim and carries a panic-hook location.
    if matches!(
        report.export,
        "dispatch_raw_rdp" | "dispatch_captured_raw_rdp"
    ) && report.location.is_none()
        && report.backtrace.is_none()
        && report.guest_thread.is_some()
    {
        if let Some(reason) = fn64_abi::last_render_error() {
            prop_assert_eq!(&report.message, &format!("{}: {reason}", report.export));
            prop_assert_eq!(fn64_abi::session_crash(), Some(report.clone()));
            prop_assert_eq!(fn64_abi::device_snapshot().pending_dpc, None);
            return Ok(());
        }
    }
    check_allowed_error(report, KNOWN_PENDING_ABI_MMIO_PANICS, context)
}

fn check_allowed_error(
    err: &GuestCrashReport,
    allowlist: &[&str],
    context: &str,
) -> Result<(), TestCaseError> {
    if allowlist.iter().any(|needle| err.message.contains(needle)) {
        Ok(())
    } else {
        Err(TestCaseError::fail(format!(
            "{context}: unexpected guest fault or caught panic: {err}"
        )))
    }
}

/// Representative KSEG1 addresses across PI, SI, SP, DP, AI, VI, MI, RI, and
/// direct PIF RAM.
const ABI_MMIO_CANDIDATES: &[u32] = &[
    // SP
    0xA404_0000, // SP_MEM_ADDR
    0xA404_0004, // SP_DRAM_ADDR
    0xA404_0008, // SP_RD_LEN
    0xA404_000C, // SP_WR_LEN
    0xA404_0014, // SP_DMA_FULL
    0xA404_0018, // SP_DMA_BUSY
    0xA404_001C, // SP_SEMAPHORE
    0xA408_0000, // SP_PC
    // DP
    0xA410_0000, // DPC_START
    0xA410_0004, // DPC_END
    0xA410_0008, // DPC_CURRENT
    0xA410_000C, // DPC_STATUS
    0xA410_0010, // DPC_CLOCK
    0xA410_0014, // DPC_BUFBUSY
    0xA410_0018, // DPC_PIPEBUSY
    0xA410_001C, // DPC_TMEM
    // MI
    0xA430_0000, // MI_MODE
    0xA430_0004, // MI_VERSION
    0xA430_0008, // MI_INTR
    0xA430_000C, // MI_INTR_MASK
    // VI
    0xA440_0000, // VI_STATUS
    0xA440_0004, // VI_ORIGIN
    0xA440_0008, // VI_WIDTH
    0xA440_000C, // VI_INTR
    0xA440_0010, // VI_CURRENT
    0xA440_0018, // VI_V_SYNC
    0xA440_001C, // VI_H_SYNC
    0xA440_0030, // VI_X_SCALE
    0xA440_0034, // VI_Y_SCALE
    // AI
    0xA450_0000, // AI_DRAM_ADDR
    0xA450_0004, // AI_LEN
    0xA450_0008, // AI_CONTROL
    0xA450_000C, // AI_STATUS
    0xA450_0010, // AI_DACRATE
    0xA450_0014, // AI_BITRATE
    // PI
    0xA460_0000, // PI_DRAM_ADDR
    0xA460_0004, // PI_CART_ADDR
    0xA460_0008, // PI_RD_LEN
    0xA460_000C, // PI_WR_LEN
    0xA460_0010, // PI_STATUS
    0xA460_0014, // PI_DOM1_LAT
    0xA460_0018, // PI_DOM1_PWD
    0xA460_001C, // PI_DOM1_PGS
    0xA460_0020, // PI_DOM1_RLS
    0xA460_0024, // PI_DOM2_LAT
    0xA460_0028, // PI_DOM2_PWD
    0xA460_002C, // PI_DOM2_PGS
    0xA460_0030, // PI_DOM2_RLS
    // RI
    0xA470_0000, // RI_MODE
    0xA470_0004, // RI_CONFIG
    0xA470_0008, // RI_CURRENT_LOAD
    0xA470_000C, // RI_SELECT
    0xA470_0010, // RI_REFRESH
    0xA470_0014, // RI_LATENCY
    0xA470_0018, // RI_RERROR
    0xA470_001C, // RI_WERROR
    // SI
    0xA480_0000, // SI_DRAM_ADDR
    0xA480_0004, // SI_PIF_ADDR_RD64B
    0xA480_0010, // SI_PIF_ADDR_WR64B
    0xA480_0018, // SI_STATUS
    // Direct PIF RAM word window
    0xBFC0_07C0,
    0xBFC0_07E0,
    0xBFC0_07FC,
];

fn sign_extend_kseg1(addr: u32) -> u64 {
    addr as i32 as i64 as u64
}

fn joybus_address_crc(address: u16) -> u8 {
    let mut block_address = (address >> 5) & 0x07FF;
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

fn encode_accessory_addr(address: u16, corrupt_crc_xor: u8) -> [u8; 2] {
    let aligned = address & 0xFFE0;
    let crc = (joybus_address_crc(aligned) ^ (corrupt_crc_xor & 0x1F)) & 0x1F;
    (aligned | u16::from(crc)).to_be_bytes()
}

fn write_pif_frame_to_rdram(rdram: *mut u8, offset: u32, frame: &[u8; 64]) {
    let storage = unsafe { RdramPtr::from_storage_ptr(rdram) };
    for (i, &byte) in frame.iter().enumerate() {
        unsafe { storage.write_u8(RdramAddr::from_offset(offset + i as u32), byte) };
    }
}

fn mbc3_gb_rom() -> Vec<u8> {
    let mut rom = vec![0u8; 0x8000];
    rom[0x0147] = 0x10;
    rom[0x0148] = 0x00;
    rom[0x0149] = 0x03;
    rom
}

#[derive(Clone, Debug)]
enum GuestAction {
    ReadW(u32),
    WriteW(u32, u32),
    WritePifFrameAndWr64b([u8; 64]),
    StartPifRd64b,
}

thread_local! {
    static GUEST_QUEUE: RefCell<VecDeque<GuestAction>> = const { RefCell::new(VecDeque::new()) };
}

extern "C" fn fuzz_guest_entry(rdram: *mut u8, _ctx: *mut RecompContext) {
    loop {
        let next = GUEST_QUEUE.with(|q| q.borrow_mut().pop_front());
        match next {
            Some(GuestAction::ReadW(addr)) => {
                let _ = fn64_c_mmio_read_w(sign_extend_kseg1(addr));
            }
            Some(GuestAction::WriteW(addr, value)) => {
                fn64_c_mmio_write_w(sign_extend_kseg1(addr), value);
            }
            Some(GuestAction::WritePifFrameAndWr64b(frame)) => {
                write_pif_frame_to_rdram(rdram, SI_BUF_OFFSET, &frame);
                fn64_c_mmio_write_w(sign_extend_kseg1(0xA480_0000), SI_BUF_OFFSET);
                fn64_c_mmio_write_w(sign_extend_kseg1(0xA480_0010), 0x1FC0_07C0);
            }
            Some(GuestAction::StartPifRd64b) => {
                fn64_c_mmio_write_w(sign_extend_kseg1(0xA480_0000), SI_BUF_OFFSET);
                fn64_c_mmio_write_w(sign_extend_kseg1(0xA480_0004), 0x1FC0_07C0);
            }
            None => {}
        }
        // Yield back to the host while keeping thread 1 runnable.
        for _ in 0..BACKEDGE_YIELD_ITERS {
            fn64_c_backedge();
        }
    }
}

struct CoroutineAbiSession {
    rdram: Vec<u8>,
    now: u64,
}

impl CoroutineAbiSession {
    fn new(save_type: Option<CartridgeSaveType>) -> Self {
        install_crash_panic_hook();
        let _ = teardown_and_reset_session();
        GUEST_QUEUE.with(|q| q.borrow_mut().clear());
        let mut rom = vec![0x5Au8; ROM_LEN];
        rom[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        load_rom(rom);
        configure_tv_type(TvType::Ntsc);
        if let Some(st) = save_type {
            set_cartridge_save(st, Box::new(InMemorySaveStorage::new(st.byte_len())));
        }
        let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
        let mut backend = ReferenceBackend::new();
        backend
            .create(&RenderConfig::ntsc(320, 240))
            .expect("ReferenceBackend::create");
        set_render_backend(Box::new(backend), rdram.len());
        // SAFETY: `Drop` calls `teardown_and_reset_session` before `rdram` drops.
        unsafe {
            boot_thread0(
                rdram.as_mut_ptr(),
                rdram.len(),
                fuzz_guest_entry,
                1,
                10,
            );
        }
        Self { rdram, now: 0 }
    }

    fn run_guest_action(&mut self, action: GuestAction) -> Result<(), GuestCrashReport> {
        GUEST_QUEUE.with(|q| q.borrow_mut().push_back(action));
        try_run_one_step().map(|_| ())
    }

    fn advance(&mut self, delta: u64) -> Result<(), GuestCrashReport> {
        self.now = sim_time().max(self.now).saturating_add(delta);
        try_advance_virtual_time(self.now).map(|_| ())
    }
}

impl Drop for CoroutineAbiSession {
    fn drop(&mut self) {
        GUEST_QUEUE.with(|q| q.borrow_mut().clear());
        let _ = teardown_and_reset_session();
    }
}

#[derive(Clone, Debug)]
enum AbiMmioOp {
    Read { addr: u32 },
    Write { addr: u32, value: u32 },
    Advance { delta: u64 },
}

fn edge_u32() -> impl Strategy<Value = u32> {
    prop_oneof![
        3 => any::<u32>(),
        2 => prop_oneof![
            Just(0u32),
            Just(1u32),
            Just(3u32),
            Just(7u32),
            Just(0x0000_007Fu32),
            Just(0x0000_2000u32),
            Just(0x007F_FFF8u32),
            Just(0x00FF_FFFFu32),
            Just(0x1000_0000u32),
            Just(0x0800_0000u32),
            Just(0xFFFF_FFFFu32),
        ],
    ]
}

fn abi_mmio_op_strategy() -> impl Strategy<Value = AbiMmioOp> {
    prop_oneof![
        4 => proptest::sample::select(ABI_MMIO_CANDIDATES).prop_map(|addr| AbiMmioOp::Read { addr }),
        5 => (proptest::sample::select(ABI_MMIO_CANDIDATES), edge_u32())
            .prop_map(|(addr, value)| AbiMmioOp::Write { addr, value }),
        3 => (0u64..=100_000u64).prop_map(|delta| AbiMmioOp::Advance { delta }),
    ]
}

#[derive(Clone, Debug)]
enum AccessoryKind {
    NoPak,
    ControllerPak1Bank,
    ControllerPak4Bank,
    RumblePak,
    TransferPakEmpty,
    TransferPakCart,
}

fn accessory_kind_strategy() -> impl Strategy<Value = AccessoryKind> {
    prop_oneof![
        Just(AccessoryKind::NoPak),
        Just(AccessoryKind::ControllerPak1Bank),
        Just(AccessoryKind::ControllerPak4Bank),
        Just(AccessoryKind::RumblePak),
        Just(AccessoryKind::TransferPakEmpty),
        Just(AccessoryKind::TransferPakCart),
    ]
}

fn configure_port0(kind: &AccessoryKind) {
    match kind {
        AccessoryKind::NoPak => set_controller_port_state(0, PortState::StandardControllerNoPak),
        AccessoryKind::ControllerPak1Bank => {
            set_controller_port_state(0, PortState::StandardControllerControllerPak);
            set_controller_pak_bank_count(0, ControllerPakBankCount::new(1).unwrap());
        }
        AccessoryKind::ControllerPak4Bank => {
            set_controller_port_state(0, PortState::StandardControllerControllerPak);
            set_controller_pak_bank_count(0, ControllerPakBankCount::new(4).unwrap());
        }
        AccessoryKind::RumblePak => {
            set_controller_port_state(0, PortState::StandardControllerRumblePak);
        }
        AccessoryKind::TransferPakEmpty => {
            set_controller_port_state(0, PortState::StandardControllerTransferPak);
        }
        AccessoryKind::TransferPakCart => {
            set_controller_port_state(0, PortState::StandardControllerTransferPak);
            insert_transfer_pak_cartridge(0, mbc3_gb_rom(), None).expect("valid GB cart");
        }
    }
}

#[derive(Clone, Debug)]
enum JoybusPacketOp {
    RawFrame { frame: [u8; 64] },
    AccessoryRead { address: u16, corrupt_crc: u8, control: u8 },
    AccessoryWrite { address: u16, corrupt_crc: u8, payload: [u8; 32], control: u8 },
    EepromRead { block: u8 },
    EepromWrite { block: u8, payload: [u8; 8] },
    Advance { delta: u64 },
}

fn joybus_op_strategy() -> impl Strategy<Value = JoybusPacketOp> {
    prop_oneof![
        2 => any::<[u8; 64]>().prop_map(|frame| JoybusPacketOp::RawFrame { frame }),
        3 => (
            prop_oneof![any::<u16>(), 0x8000u16..=0xFFFFu16],
            prop_oneof![Just(0u8), 1u8..=31u8],
            prop_oneof![Just(0x01u8), Just(0x02u8), Just(0x03u8), any::<u8>()],
        )
            .prop_map(|(address, corrupt_crc, control)| JoybusPacketOp::AccessoryRead {
                address,
                corrupt_crc,
                control,
            }),
        3 => (
            prop_oneof![any::<u16>(), 0x8000u16..=0xFFFFu16],
            prop_oneof![Just(0u8), 1u8..=31u8],
            any::<[u8; 32]>(),
            prop_oneof![Just(0x01u8), Just(0x02u8), Just(0x03u8), any::<u8>()],
        )
            .prop_map(|(address, corrupt_crc, payload, control)| JoybusPacketOp::AccessoryWrite {
                address,
                corrupt_crc,
                payload,
                control,
            }),
        2 => any::<u8>().prop_map(|block| JoybusPacketOp::EepromRead { block }),
        2 => (any::<u8>(), any::<[u8; 8]>())
            .prop_map(|(block, payload)| JoybusPacketOp::EepromWrite { block, payload }),
        2 => (0u64..=2_000_000u64).prop_map(|delta| JoybusPacketOp::Advance { delta }),
    ]
}

fn build_joybus_frame(op: &JoybusPacketOp) -> Option<[u8; 64]> {
    match op {
        JoybusPacketOp::RawFrame { frame } => Some(*frame),
        JoybusPacketOp::AccessoryRead {
            address,
            corrupt_crc,
            control,
        } => {
            let mut frame = [0xFEu8; 64];
            let [hi, lo] = encode_accessory_addr(*address, *corrupt_crc);
            frame[0] = 0x03;
            frame[1] = 0x21;
            frame[2] = 0x02;
            frame[3] = hi;
            frame[4] = lo;
            frame[5..38].fill(0x00);
            frame[38] = 0xFE;
            frame[63] = *control;
            Some(frame)
        }
        JoybusPacketOp::AccessoryWrite {
            address,
            corrupt_crc,
            payload,
            control,
        } => {
            let mut frame = [0xFEu8; 64];
            let [hi, lo] = encode_accessory_addr(*address, *corrupt_crc);
            frame[0] = 0x23;
            frame[1] = 0x01;
            frame[2] = 0x03;
            frame[3] = hi;
            frame[4] = lo;
            frame[5..37].copy_from_slice(payload);
            frame[37] = 0x00;
            frame[38] = 0xFE;
            frame[63] = *control;
            Some(frame)
        }
        JoybusPacketOp::EepromRead { block } => {
            let mut frame = [0xFEu8; 64];
            frame[0] = 0x00;
            frame[1] = 0x00;
            frame[2] = 0x00;
            frame[3] = 0x00;
            frame[4] = 0x02;
            frame[5] = 0x08;
            frame[6] = 0x04;
            frame[7] = *block;
            frame[8..16].fill(0x00);
            frame[16] = 0xFE;
            frame[63] = 0x01;
            Some(frame)
        }
        JoybusPacketOp::EepromWrite { block, payload } => {
            let mut frame = [0xFEu8; 64];
            frame[0] = 0x00;
            frame[1] = 0x00;
            frame[2] = 0x00;
            frame[3] = 0x00;
            frame[4] = 0x0A;
            frame[5] = 0x01;
            frame[6] = 0x05;
            frame[7] = *block;
            frame[8..16].copy_from_slice(payload);
            frame[16] = 0x00;
            frame[17] = 0xFE;
            frame[63] = 0x01;
            Some(frame)
        }
        JoybusPacketOp::Advance { .. } => None,
    }
}

#[derive(Clone, Debug)]
enum FlashOp {
    WriteCommand { word: u32 },
    ReadStatusWord { offset: u32 },
    PiDmaFromFlash { dram_off: u32, flash_off: u32, len: u32 },
    PiDmaToFlash { dram_off: u32, flash_off: u32, len: u32 },
    Advance { delta: u64 },
}

fn flash_op_strategy() -> impl Strategy<Value = FlashOp> {
    prop_oneof![
        5 => prop_oneof![
            Just(0x3C00_0000u32),
            (0u32..=127u32).prop_map(|s| 0x4B00_0000u32 | s),
            Just(0x7800_0000u32),
            (0u32..=1023u32).prop_map(|p| 0xA500_0000u32 | p),
            Just(0xB400_0000u32),
            Just(0xD200_0000u32),
            Just(0xE100_0000u32),
            Just(0xF000_0000u32),
            any::<u32>(),
        ]
        .prop_map(|word| FlashOp::WriteCommand { word }),
        3 => (0u32..=0xFFFCu32)
            .prop_map(|o| FlashOp::ReadStatusWord { offset: o & !3 }),
        2 => (
            (0u32..=0x8000u32).prop_map(|o| o & !7),
            (0u32..=0x1_FF80u32).prop_map(|o| o & !1),
            prop_oneof![Just(7u32), Just(127u32), Just(255u32)],
        )
            .prop_map(|(dram_off, flash_off, len)| FlashOp::PiDmaFromFlash {
                dram_off,
                flash_off,
                len,
            }),
        2 => (
            (0u32..=0x8000u32).prop_map(|o| o & !7),
            (0u32..=0x1_FF80u32).prop_map(|o| o & !1),
            prop_oneof![Just(7u32), Just(127u32)],
        )
            .prop_map(|(dram_off, flash_off, len)| FlashOp::PiDmaToFlash {
                dram_off,
                flash_off,
                len,
            }),
        3 => (0u64..=30_000_000u64).prop_map(|delta| FlashOp::Advance { delta }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        cases: 128,
        ..ProptestConfig::default()
    })]

    /// Fuzz randomized MMIO reads and writes across PI, SI, SP, DP, AI, VI,
    /// MI, RI, and direct PIF RAM through `fn64-abi`.
    #[test]
    fn abi_raw_mmio_boundary_fuzz(
        ops in prop::collection::vec(abi_mmio_op_strategy(), 1..=20),
    ) {
        let mut session = CoroutineAbiSession::new(Some(CartridgeSaveType::Eeprom4k));
        for op in ops {
            let outcome = match op {
                AbiMmioOp::Read { addr } => session.run_guest_action(GuestAction::ReadW(addr)),
                AbiMmioOp::Write { addr, value } => {
                    session.run_guest_action(GuestAction::WriteW(addr, value))
                }
                AbiMmioOp::Advance { delta } => session.advance(delta),
            };
            if let Err(err) = outcome {
                check_mmio_error(&err, "ABI MMIO")?;
                break;
            }
        }
    }

    /// Fuzz Joybus/PIF frames, bad CRCs, Controller Pak upper-half writes,
    /// Rumble Pak `0x8000..=0xFFFF`, Transfer Pak, and EEPROM busy/overlap
    /// through live SI DMA (`WR64B` + `RD64B`).
    #[test]
    fn abi_joybus_pif_accessory_and_eeprom_fuzz(
        accessory in accessory_kind_strategy(),
        eeprom_16k in any::<bool>(),
        ops in prop::collection::vec(joybus_op_strategy(), 1..=12),
    ) {
        let save_type = if eeprom_16k {
            CartridgeSaveType::Eeprom16k
        } else {
            CartridgeSaveType::Eeprom4k
        };
        let mut session = CoroutineAbiSession::new(Some(save_type));
        configure_port0(&accessory);
        for op in ops {
            let step_err = match op {
                JoybusPacketOp::Advance { delta } => session.advance(delta).err(),
                other => {
                    if let Some(frame) = build_joybus_frame(&other) {
                        session
                            .run_guest_action(GuestAction::WritePifFrameAndWr64b(frame))
                            .and_then(|()| session.advance(20_000))
                            .and_then(|()| session.run_guest_action(GuestAction::StartPifRd64b))
                            .and_then(|()| session.advance(500_000))
                            .err()
                    } else {
                        None
                    }
                }
            };
            if let Some(err) = step_err {
                check_allowed_error(&err, KNOWN_PENDING_ABI_JOYBUS_PANICS, "ABI Joybus/PIF")?;
                break;
            }
        }
    }

    /// Fuzz FlashRAM hardware commands (including arbitrary/invalid CIR opcodes),
    /// reads, PI Dom2 DMA, and mid-operation save/restore round-trips.
    #[test]
    fn abi_flash_commands_and_save_restore_fuzz(
        ops in prop::collection::vec(flash_op_strategy(), 1..=16),
    ) {
        let mut session = CoroutineAbiSession::new(Some(CartridgeSaveType::FlashRam));
        for (idx, op) in ops.iter().enumerate() {
            let outcome = match *op {
                FlashOp::WriteCommand { word } => {
                    session.run_guest_action(GuestAction::WriteW(0xA801_0000, word))
                }
                FlashOp::ReadStatusWord { offset } => {
                    session.run_guest_action(GuestAction::ReadW(0xA800_0000 + offset))
                }
                FlashOp::PiDmaFromFlash {
                    dram_off,
                    flash_off,
                    len,
                } => session
                    .run_guest_action(GuestAction::WriteW(0xA460_0000, dram_off))
                    .and_then(|()| {
                        session.run_guest_action(GuestAction::WriteW(
                            0xA460_0004,
                            0x0800_0000 + flash_off,
                        ))
                    })
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA460_000C, len)))
                    .and_then(|()| session.advance(200_000)),
                FlashOp::PiDmaToFlash {
                    dram_off,
                    flash_off,
                    len,
                } => session
                    .run_guest_action(GuestAction::WriteW(0xA460_0000, dram_off))
                    .and_then(|()| {
                        session.run_guest_action(GuestAction::WriteW(
                            0xA460_0004,
                            0x0800_0000 + flash_off,
                        ))
                    })
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA460_0008, len)))
                    .and_then(|()| session.advance(200_000)),
                FlashOp::Advance { delta } => session.advance(delta),
            };
            if let Err(err) = outcome {
                check_allowed_error(&err, KNOWN_PENDING_ABI_FLASH_PANICS, "ABI Flash")?;
                break;
            }

            #[cfg(feature = "recomp-rs")]
            if idx == ops.len() / 2 && save_state::blocker().is_none() {
                if let Ok(bytes) = save_state::capture() {
                    let loaded = save_state::LoadableState::decode(&bytes)
                        .expect("captured save state must decode");
                    loaded.restore().expect("captured save state must restore");
                }
            }
            #[cfg(not(feature = "recomp-rs"))]
            let _ = idx;
        }
    }

    /// Fuzz valid FlashRAM hardware commands, reads, PI Dom2 DMA, and mid-operation
    /// save/restore round-trips. Zero panics are allowed on valid Flash commands.
    #[test]
    fn abi_flash_valid_commands_and_save_restore_never_panic(
        ops in prop::collection::vec(
            prop_oneof![
                5 => prop_oneof![
                    Just(0x3C00_0000u32),
                    (0u32..=127u32).prop_map(|s| 0x4B00_0000u32 | s),
                    Just(0x7800_0000u32),
                    (0u32..=1023u32).prop_map(|p| 0xA500_0000u32 | p),
                    Just(0xB400_0000u32),
                    Just(0xD200_0000u32),
                    Just(0xE100_0000u32),
                    Just(0xF000_0000u32),
                ]
                .prop_map(|word| FlashOp::WriteCommand { word }),
                3 => (0u32..=0xFFFCu32)
                    .prop_map(|o| FlashOp::ReadStatusWord { offset: o & !3 }),
                2 => (
                    (0u32..=0x8000u32).prop_map(|o| o & !7),
                    (0u32..=0x1_FF80u32).prop_map(|o| o & !1),
                    prop_oneof![Just(7u32), Just(127u32), Just(255u32)],
                )
                    .prop_map(|(dram_off, flash_off, len)| FlashOp::PiDmaFromFlash {
                        dram_off,
                        flash_off,
                        len,
                    }),
                2 => (
                    (0u32..=0x8000u32).prop_map(|o| o & !7),
                    (0u32..=0x1_FF80u32).prop_map(|o| o & !1),
                    prop_oneof![Just(7u32), Just(127u32)],
                )
                    .prop_map(|(dram_off, flash_off, len)| FlashOp::PiDmaToFlash {
                        dram_off,
                        flash_off,
                        len,
                    }),
                3 => (0u64..=30_000_000u64).prop_map(|delta| FlashOp::Advance { delta }),
            ],
            1..=16,
        ),
    ) {
        let mut session = CoroutineAbiSession::new(Some(CartridgeSaveType::FlashRam));
        for (idx, op) in ops.iter().enumerate() {
            let outcome = match *op {
                FlashOp::WriteCommand { word } => {
                    session.run_guest_action(GuestAction::WriteW(0xA801_0000, word))
                }
                FlashOp::ReadStatusWord { offset } => {
                    session.run_guest_action(GuestAction::ReadW(0xA800_0000 + offset))
                }
                FlashOp::PiDmaFromFlash {
                    dram_off,
                    flash_off,
                    len,
                } => session
                    .run_guest_action(GuestAction::WriteW(0xA460_0000, dram_off))
                    .and_then(|()| {
                        session.run_guest_action(GuestAction::WriteW(
                            0xA460_0004,
                            0x0800_0000 + flash_off,
                        ))
                    })
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA460_000C, len)))
                    .and_then(|()| session.advance(200_000)),
                FlashOp::PiDmaToFlash {
                    dram_off,
                    flash_off,
                    len,
                } => session
                    .run_guest_action(GuestAction::WriteW(0xA460_0000, dram_off))
                    .and_then(|()| {
                        session.run_guest_action(GuestAction::WriteW(
                            0xA460_0004,
                            0x0800_0000 + flash_off,
                        ))
                    })
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA460_0008, len)))
                    .and_then(|()| session.advance(200_000)),
                FlashOp::Advance { delta } => session.advance(delta),
            };
            prop_assert!(
                outcome.is_ok(),
                "unexpected valid-Flash panic: {:?}",
                outcome.err()
            );

            #[cfg(feature = "recomp-rs")]
            if idx == ops.len() / 2 && save_state::blocker().is_none() {
                if let Ok(bytes) = save_state::capture() {
                    let loaded = save_state::LoadableState::decode(&bytes)
                        .expect("captured save state must decode");
                    loaded.restore().expect("captured save state must restore");
                }
            }
            #[cfg(not(feature = "recomp-rs"))]
            let _ = idx;
        }
    }

    /// Fuzz Rumble Pak `0x8000..=0xFFFF` reads/writes (valid CRC) and EEPROM
    /// busy reads / overlapping writes through live SI DMA. Zero panics are
    /// allowed on this already-hardened boundary.
    #[test]
    fn abi_rumble_and_eeprom_valid_crc_never_panic(
        eeprom_16k in any::<bool>(),
        ops in prop::collection::vec(
            prop_oneof![
                3 => (0x8000u16..=0xFFFFu16).prop_map(|address| JoybusPacketOp::AccessoryRead {
                    address,
                    corrupt_crc: 0,
                    control: 0x01,
                }),
                3 => (0x8000u16..=0xFFFFu16, any::<[u8; 32]>()).prop_map(|(address, payload)| {
                    JoybusPacketOp::AccessoryWrite {
                        address,
                        corrupt_crc: 0,
                        payload,
                        control: 0x01,
                    }
                }),
                2 => any::<u8>().prop_map(|block| JoybusPacketOp::EepromRead { block }),
                2 => (any::<u8>(), any::<[u8; 8]>())
                    .prop_map(|(block, payload)| JoybusPacketOp::EepromWrite { block, payload }),
                2 => (0u64..=2_000_000u64).prop_map(|delta| JoybusPacketOp::Advance { delta }),
            ],
            1..=16,
        ),
    ) {
        let save_type = if eeprom_16k {
            CartridgeSaveType::Eeprom16k
        } else {
            CartridgeSaveType::Eeprom4k
        };
        let mut session = CoroutineAbiSession::new(Some(save_type));
        configure_port0(&AccessoryKind::RumblePak);
        for op in ops {
            let outcome = match op {
                JoybusPacketOp::Advance { delta } => session.advance(delta),
                other => {
                    let frame = build_joybus_frame(&other).expect("non-advance frame");
                    session
                        .run_guest_action(GuestAction::WritePifFrameAndWr64b(frame))
                        .and_then(|()| session.advance(20_000))
                        .and_then(|()| session.run_guest_action(GuestAction::StartPifRd64b))
                        .and_then(|()| session.advance(500_000))
                }
            };
            prop_assert!(
                outcome.is_ok(),
                "unexpected panic on Rumble Pak 0x8000..=0xFFFF / EEPROM busy path: {:?}",
                outcome.err()
            );
        }
    }

    /// Fuzz identified Controller Pak (1-bank / 4-bank), Rumble Pak, and
    /// Transfer Pak with valid control byte `0x01` (plus `0x03` combined test),
    /// ensuring full Joybus wire completion (`500_000` cycles) reaches every
    /// accessory command handler (`0x02`/`0x03`, upper-half `0x8000+`, bad CRC).
    #[test]
    fn abi_identified_accessory_and_pak_upper_half_fuzz(
        accessory in accessory_kind_strategy(),
        ops in prop::collection::vec(
            prop_oneof![
                3 => (
                    prop_oneof![any::<u16>(), 0x8000u16..=0xFFFFu16],
                    prop_oneof![Just(0u8), 1u8..=31u8],
                ).prop_map(|(address, corrupt_crc)| JoybusPacketOp::AccessoryRead {
                    address,
                    corrupt_crc,
                    control: 0x01,
                }),
                4 => (
                    prop_oneof![any::<u16>(), 0x8000u16..=0xFFFFu16],
                    prop_oneof![Just(0u8), 1u8..=31u8],
                    any::<[u8; 32]>(),
                    prop_oneof![Just(0x01u8), Just(0x01u8), Just(0x01u8), Just(0x03u8)],
                ).prop_map(|(address, corrupt_crc, payload, control)| JoybusPacketOp::AccessoryWrite {
                    address,
                    corrupt_crc,
                    payload,
                    control,
                }),
            ],
            1..=10,
        ),
    ) {
        let mut session = CoroutineAbiSession::new(Some(CartridgeSaveType::Eeprom4k));
        configure_port0(&accessory);
        // Send Joybus Info (0x00) first so any inserted accessory is Identified.
        let mut info_frame = [0xFEu8; 64];
        info_frame[0] = 0x01;
        info_frame[1] = 0x03;
        info_frame[2] = 0x00;
        info_frame[3..6].fill(0x00);
        info_frame[6] = 0xFE;
        info_frame[63] = 0x01;
        prop_assert!(
            session
                .run_guest_action(GuestAction::WritePifFrameAndWr64b(info_frame))
                .and_then(|()| session.advance(20_000))
                .and_then(|()| session.run_guest_action(GuestAction::StartPifRd64b))
                .and_then(|()| session.advance(500_000))
                .is_ok()
        );
        // Verify Joybus Info actually ran and returned standard controller ID (0x05, 0x00).
        let storage = unsafe { RdramPtr::from_storage_ptr(session.rdram.as_mut_ptr()) };
        let id0 = unsafe { storage.read_u8(RdramAddr::from_offset(SI_BUF_OFFSET + 3)) };
        let id1 = unsafe { storage.read_u8(RdramAddr::from_offset(SI_BUF_OFFSET + 4)) };
        prop_assert_eq!((id0, id1), (0x05, 0x00), "Joybus Info probe must reach execute_pif_commands");

        for op in ops {
            let frame = build_joybus_frame(&op).expect("accessory packet frame");
            let step_err = session
                .run_guest_action(GuestAction::WritePifFrameAndWr64b(frame))
                .and_then(|()| session.advance(20_000))
                .and_then(|()| session.run_guest_action(GuestAction::StartPifRd64b))
                .and_then(|()| session.advance(500_000))
                .err();
            if let Some(err) = step_err {
                check_allowed_error(&err, KNOWN_PENDING_ABI_JOYBUS_PANICS, "ABI Identified Accessory")?;
                break;
            }
        }
    }

    /// Deep stateful multi-step fuzzing over modeled PI/SI/SP/DP/AI/VI/MI
    /// registers (excluding RI/MI_VERSION so cases run all 24 steps deep):
    /// exercises `0xFFFF_FFFF` PI lengths, odd/misaligned addresses,
    /// overlapping kicks, back-to-back direct PIF RAM writes, DPC
    /// FREEZE/FLUSH/reset permutations, AI_CONTROL 1->0 while active, and
    /// mid-transfer `save_state::capture()`/`restore()` round-trips.
    #[test]
    fn abi_stateful_device_permutations_and_save_restore_fuzz(
        ops in prop::collection::vec(
            prop_oneof![
                // PI DMA & status/reset permutations (including 0xFFFF_FFFF, odd addresses, overlaps)
                2 => (
                    prop_oneof![Just(0x0000_2000u32), Just(0x0000_2001u32), Just(0x0000_2003u32), Just(0x0000_2006u32), Just(0x007F_FFF8u32)],
                    prop_oneof![Just(0x1000_0000u32), Just(0x1000_0001u32), Just(0x1000_0002u32), Just(0x0800_0000u32)],
                    prop_oneof![Just(0u32), Just(1u32), Just(7u32), Just(127u32), Just(0xFFFF_FFFFu32), Just(0x0100_0007u32)],
                    any::<bool>(),
                ).prop_map(|(dram, cart, len, is_rd)| (0u8, dram, cart, len, is_rd)),
                // PI_STATUS reset/ack (valid bits 0..=3)
                1 => (0u32..=3u32).prop_map(|v| (1u8, v, 0, 0, false)),
                // Back-to-back direct PIF RAM word writes + reads
                2 => (
                    prop_oneof![Just(0xBFC0_07C0u32), Just(0xBFC0_07D0u32), Just(0xBFC0_07FCu32)],
                    prop_oneof![Just(0u32), Just(1u32), Just(8u32), any::<u32>()],
                ).prop_map(|(addr, val)| (2u8, addr, val, 0, false)),
                // DPC FREEZE/FLUSH/XBUS/start/end permutations
                2 => (
                    prop_oneof![Just(0x0000_3000u32), Just(0x0000_3008u32), Just(0x0000_3010u32)],
                    prop_oneof![Just(0x0000_3000u32), Just(0x0000_3008u32), Just(0x0000_3010u32)],
                    prop_oneof![Just(0x0001u32), Just(0x0002u32), Just(0x0004u32), Just(0x0008u32), Just(0x0010u32), Just(0x0020u32), Just(0x03FFu32)],
                ).prop_map(|(start, end, status)| (3u8, start, end, status, false)),
                // AI_DRAM_ADDR / AI_LEN / AI_CONTROL / AI_DACRATE / AI_BITRATE permutations
                2 => (
                    prop_oneof![Just(0u32), Just(8u32), Just(64u32), Just(0xFFFF_FFFFu32)],
                    prop_oneof![Just(0u32), Just(1u32)],
                    prop_oneof![Just(0x3FFu32), Just(0x450u32), Just(0x3FFFu32)],
                ).prop_map(|(len, ctrl, dac)| (4u8, len, ctrl, dac, false)),
                // VI mode/line/intr & MI_INTR_MASK permutations (including both-bits-set pairs)
                2 => (
                    prop_oneof![Just(0u32), Just(2u32), Just(3u32), Just(0x3FFu32)],
                    prop_oneof![Just(0x0FFFu32), Just(0x0555u32), Just(0x0AAAu32), Just(0x0003u32)],
                ).prop_map(|(vi_v, mi_mask)| (5u8, vi_v, mi_mask, 0, false)),
                // SP DMA overlapping kicks & semaphore reads/writes
                2 => (
                    prop_oneof![Just(0x0000u32), Just(0x1000u32), Just(0x0FF8u32)],
                    prop_oneof![Just(7u32), Just(63u32), Just(0xFFF), Just(0xFFFF_FFFFu32)],
                    any::<bool>(),
                ).prop_map(|(mem, len, is_wr)| (6u8, mem, len, 0, is_wr)),
                // Time advance (partial mid-transfer & full completion)
                3 => prop_oneof![Just(0u64), 1u64..=500u64, 501u64..=50_000u64]
                    .prop_map(|dt| (7u8, dt as u32, 0, 0, false)),
            ],
            1..=24,
        ),
    ) {
        let mut session = CoroutineAbiSession::new(Some(CartridgeSaveType::Eeprom4k));
        for (idx, (kind, a, b, c, flag)) in ops.iter().copied().enumerate() {
            let step = match kind {
                0 => session
                    .run_guest_action(GuestAction::WriteW(0xA460_0000, a))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA460_0004, b)))
                    .and_then(|()| {
                        let reg = if flag { 0xA460_0008 } else { 0xA460_000C };
                        session.run_guest_action(GuestAction::WriteW(reg, c))
                    })
                    .and_then(|()| session.run_guest_action(GuestAction::ReadW(0xA460_0010))),
                1 => session.run_guest_action(GuestAction::WriteW(0xA460_0010, a)),
                2 => session
                    .run_guest_action(GuestAction::WriteW(a, b))
                    .and_then(|()| session.run_guest_action(GuestAction::ReadW(a))),
                3 => session
                    .run_guest_action(GuestAction::WriteW(0xA410_000C, c))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA410_0000, a)))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA410_0004, b)))
                    .and_then(|()| session.run_guest_action(GuestAction::ReadW(0xA410_000C))),
                4 => session
                    .run_guest_action(GuestAction::WriteW(0xA450_0010, c))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA450_0000, 0x4000)))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA450_0004, a)))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA450_0008, b)))
                    .and_then(|()| session.run_guest_action(GuestAction::ReadW(0xA450_000C))),
                5 => session
                    .run_guest_action(GuestAction::WriteW(0xA440_0000, a))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA440_000C, a)))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA430_000C, b)))
                    .and_then(|()| session.run_guest_action(GuestAction::ReadW(0xA440_0010)))
                    .and_then(|()| session.run_guest_action(GuestAction::ReadW(0xA430_0008))),
                6 => session
                    .run_guest_action(GuestAction::WriteW(0xA404_0000, a))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA404_0004, 0x5000)))
                    .and_then(|()| {
                        let reg = if flag { 0xA404_000C } else { 0xA404_0008 };
                        session.run_guest_action(GuestAction::WriteW(reg, b))
                    })
                    .and_then(|()| session.run_guest_action(GuestAction::ReadW(0xA404_001C)))
                    .and_then(|()| session.run_guest_action(GuestAction::WriteW(0xA404_001C, 0))),
                _ => session.advance(u64::from(a)),
            };
            if let Err(err) = step {
                check_mmio_error(&err, "ABI stateful MMIO")?;
                break;
            }
            #[cfg(feature = "recomp-rs")]
            if idx == ops.len() / 2 && save_state::blocker().is_none() {
                if let Ok(bytes) = save_state::capture() {
                    let loaded = save_state::LoadableState::decode(&bytes)
                        .expect("captured save state must decode");
                    loaded.restore().expect("captured save state must restore");
                }
            }
            #[cfg(not(feature = "recomp-rs"))]
            let _ = idx;
        }
    }
}

/// SI copies the PIF word to RDRAM offset zero. DPC_END uses its low 24 bits.
#[test]
fn raw_dpc_triangle_without_color_target_regression() {
    let mut session = CoroutineAbiSession::new(Some(CartridgeSaveType::Eeprom4k));
    for (addr, value) in [
        (0xBFC0_07C0, 0xC800_0000),
        (0xA480_0004, 0),
        (0xA404_0000, 0),
    ] {
        session
            .run_guest_action(GuestAction::WriteW(addr, value))
            .unwrap();
    }
    let report = session
        .run_guest_action(GuestAction::WriteW(0xA410_0004, 0x1500_0020))
        .expect_err("missing G_SETCIMG must stop the guest");
    assert_eq!(report.export, "dispatch_raw_rdp");
    assert_eq!(report.location, None);
    assert!(report
        .message
        .contains("raw RDP triangle has no persistent G_SETCIMG"));
    check_mmio_error(&report, "ABI MMIO").unwrap();
    let mut caught = report.clone();
    caught.location = Some("decoder.rs:1:1".into());
    assert!(check_mmio_error(&caught, "ABI MMIO").is_err());
    assert_eq!(try_run_one_step(), Err(report));
    assert_eq!(fn64_abi::device_snapshot().pending_dpc, None);
    assert!(fn64_abi::copy_rsp_rdp_observations().is_empty());
}

#[test]
fn raw_dpc_unloaded_tile_rejects_dram_and_captured_xbus() {
    for xbus in [false, true] {
        let mut session = CoroutineAbiSession::new(Some(CartridgeSaveType::Eeprom4k));
        // SetColorImage, then a 96-byte textured triangle naming tile 4.
        session.rdram[..4].copy_from_slice(&0xff10_0007u32.to_ne_bytes());
        session.rdram[4..8].copy_from_slice(&0x1000u32.to_ne_bytes());
        session.rdram[8..12].copy_from_slice(&0xca04_0000u32.to_ne_bytes());
        if xbus {
            session
                .run_guest_action(GuestAction::WriteW(0xA404_0008, 103))
                .unwrap();
            session
                .run_guest_action(GuestAction::WriteW(0xA410_000C, 2))
                .unwrap();
        }
        let before = fn64_abi::device_snapshot();
        let report = session
            .run_guest_action(GuestAction::WriteW(0xA410_0004, 104))
            .expect_err("the reference combiner requires a decoded tile");
        assert!(
            report.message.contains("tile 4 without a decoded"),
            "{report}"
        );
        assert_eq!(report.location, None);
        assert_eq!(
            report.export,
            if xbus {
                "dispatch_captured_raw_rdp"
            } else {
                "dispatch_raw_rdp"
            },
        );
        check_mmio_error(&report, "ABI MMIO").unwrap();
        let after = fn64_abi::device_snapshot();
        assert_eq!(after.dpc_current, before.dpc_current);
        assert_eq!(after.dpc_status, before.dpc_status);
        assert_eq!(after.pending_dpc, None);
        assert!(fn64_abi::copy_rsp_rdp_observations().is_empty());
    }
}

/// Deterministic regression pinning the exact `abi_raw_mmio_boundary_fuzz`
/// counterexample (`AI_DRAM_ADDR = 0x00FF_FFFF`, `AI_LEN = 16`) and multi-word
/// 24-bit wraps across `0x0100_0000` through the live guest MMIO entrypoint.
#[test]
fn ai_dma_24bit_wrap_regression_never_panics() {
    let mut session = CoroutineAbiSession::new(Some(CartridgeSaveType::Eeprom4k));

    // Exact minimal failing input from the gate fuzz failure.
    session
        .run_guest_action(GuestAction::WriteW(0xA450_0000, 0x00FF_FFFF))
        .expect("AI_DRAM_ADDR = 0x00FF_FFFF must not panic");
    session
        .run_guest_action(GuestAction::WriteW(0xA450_0004, 16))
        .expect("AI_LEN = 16 at 0x00FF_FFF8 must wrap across 24-bit domain without panicking");
    session
        .run_guest_action(GuestAction::WriteW(0xA450_0008, 1))
        .expect("enabling AI_CONTROL must not panic");
    session
        .advance(100_000)
        .expect("advancing through wrapped AI DMA completion must not panic");

    // Multi-word wrap across 0x0100_0000 with unaligned address and length bits,
    // plus maximum 18-bit length wrap and delayed 8 KiB carry into 0x00FF_FFF8.
    for (dram_addr, len) in [
        (0x00FF_FFE8u32, 0x28u32),
        (0xFFFF_FFFFu32, 0xFFFF_FFFFu32),
        (0x00FF_FFF8u32, 0x0000_0008u32),
        (0x00FF_DFF8u32, 0x0000_0016u32),
    ] {
        session
            .run_guest_action(GuestAction::WriteW(0xA450_0000, dram_addr))
            .expect("AI_DRAM_ADDR write must not panic");
        session
            .run_guest_action(GuestAction::WriteW(0xA450_0004, len))
            .expect("AI_LEN write wrapping 24-bit domain must not panic");
        session
            .advance(100_000)
            .expect("advancing wrapped AI DMA must not panic");
    }
}
