//! Property-based hardware boundary fuzzing for `fn64-runtime` devices.
//!
//! Exercises randomized guest inputs across `DeviceFabric` (PI, SI, SP, DP,
//! AI, VI, MI, RI MMIO, direct PIF RAM stores, cart-write latches, and
//! mid-transfer save/restore round-trips), `MmioSpace`, `ControllerPak`,
//! `TransferPak`, and `PiDma` EEPROM/SRAM boundaries.
//!
//! Known-pending host panics on base commit `a323d7a2e` (queued for HW-2b) are
//! gated ONLY by exact message signature in `KNOWN_PENDING_*_PANICS` below;
//! any new or unrecognized panic fails `proptest` immediately with a shrunk
//! counterexample.

use std::panic::{catch_unwind, AssertUnwindSafe};

use fn64_runtime::device::DeviceFabricState;
use fn64_runtime::state_codec::{StateCodec, StateReader};
use fn64_runtime::{
    ControllerPak, ControllerPakBankCount, Cycles, DeviceFabric, DeviceMmioWriteEffect,
    InMemoryRom, InMemorySaveStorage, MmioAddr, MmioSpace, PiDma, RcpPiTiming, Rdram, RdramAddr,
    TransferPak, TvType, RDRAM_MMIO_WINDOW_START,
};
use proptest::prelude::*;

const ROM_LEN: usize = 0x10_000;
const RDRAM_LEN: usize = fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;

/// Known-pending `DeviceFabric` host panics on `a323d7a2e` (tracked for HW-2b).
/// Remove each entry as HW-2b lands its fix so regressions fail CI immediately.
const KNOWN_PENDING_FABRIC_PANICS: &[&str] = &[
    // Discovery F-01: 24-bit SI/PI/SP DRAM_ADDR >= 8 MiB (0x0080_0000..0x00FF_FFFF)
    // or DMA length crossing 8 MiB panics in `crates/fn64-runtime/src/rdram.rs:332`
    // (`RdramView::range` via `write_logical_bytes` / `copy_logical_bytes`)
    // instead of modeling unpopulated RDRAM / open-bus bounds.
    "write_u8: logical RDRAM range ",
    "read_u8: logical RDRAM range ",
];

/// Known-pending `MmioSpace` host panics on `a323d7a2e` (tracked for HW-2b).
const KNOWN_PENDING_MMIO_SPACE_PANICS: &[&str] = &[
    // Discovery F-02: `crates/fn64-runtime/src/mmio.rs:435,478` panics on unmodeled
    // hardware registers (e.g., MI_VERSION 0xA430_0004, RI_* 0xA470_0000..=0xA470_001C).
    "MmioSpace::read_w: unmodeled hardware register ",
    "MmioSpace::write_w: unmodeled hardware register ",
];

/// Known-pending `TransferPak` host panics. Empty since HW-2c bounded guest
/// addresses, power, bank, mode and MBC3 RTC writes, so any panic fails.
const KNOWN_PENDING_TRANSFER_PAK_PANICS: &[&str] = &[];

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}

fn check_known_pending(
    result: std::thread::Result<()>,
    allowlist: &[&str],
    context: &str,
) -> Result<(), TestCaseError> {
    match result {
        Ok(()) => Ok(()),
        Err(payload) => {
            let msg = panic_payload_message(payload);
            if allowlist.iter().any(|prefix| msg.starts_with(prefix)) {
                Ok(())
            } else {
                Err(TestCaseError::fail(format!(
                    "{context}: unexpected NEW host panic (not in known-pending list): {msg}"
                )))
            }
        }
    }
}

/// Representative offsets across all eight RCP blocks plus misaligned/gap probes.
const RCP_MMIO_CANDIDATES: &[u32] = &[
    // SP DMEM/IMEM boundaries and SP registers
    0xA400_0000,
    0xA400_0FFC,
    0xA400_1000,
    0xA400_1FFC,
    0xA404_0000, // SP_MEM_ADDR
    0xA404_0004, // SP_DRAM_ADDR
    0xA404_0008, // SP_RD_LEN
    0xA404_000C, // SP_WR_LEN
    0xA404_0010, // SP_STATUS
    0xA404_0014, // SP_DMA_FULL
    0xA404_0018, // SP_DMA_BUSY
    0xA404_001C, // SP_SEMAPHORE
    0xA408_0000, // SP_PC
    // DP command registers
    0xA410_0000, // DPC_START
    0xA410_0004, // DPC_END
    0xA410_0008, // DPC_CURRENT
    0xA410_000C, // DPC_STATUS
    0xA410_0010, // DPC_CLOCK
    0xA410_0014, // DPC_BUFBUSY
    0xA410_0018, // DPC_PIPEBUSY
    0xA410_001C, // DPC_TMEM
    // MI registers
    0xA430_0000, // MI_MODE
    0xA430_0004, // MI_VERSION
    0xA430_0008, // MI_INTR
    0xA430_000C, // MI_INTR_MASK
    // VI registers
    0xA440_0000, // VI_STATUS
    0xA440_0004, // VI_ORIGIN
    0xA440_0008, // VI_WIDTH
    0xA440_000C, // VI_INTR
    0xA440_0010, // VI_CURRENT
    0xA440_0014, // VI_BURST
    0xA440_0018, // VI_V_SYNC
    0xA440_001C, // VI_H_SYNC
    0xA440_0020, // VI_LEAP
    0xA440_0024, // VI_H_START
    0xA440_0028, // VI_V_START
    0xA440_002C, // VI_V_BURST
    0xA440_0030, // VI_X_SCALE
    0xA440_0034, // VI_Y_SCALE
    // AI registers
    0xA450_0000, // AI_DRAM_ADDR
    0xA450_0004, // AI_LEN
    0xA450_0008, // AI_CONTROL
    0xA450_000C, // AI_STATUS
    0xA450_0010, // AI_DACRATE
    0xA450_0014, // AI_BITRATE
    // PI registers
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
    // RI registers
    0xA470_0000, // RI_MODE
    0xA470_0004, // RI_CONFIG
    0xA470_0008, // RI_CURRENT_LOAD
    0xA470_000C, // RI_SELECT
    0xA470_0010, // RI_REFRESH
    0xA470_0014, // RI_LATENCY
    0xA470_0018, // RI_RERROR
    0xA470_001C, // RI_WERROR
    // SI registers
    0xA480_0000, // SI_DRAM_ADDR
    0xA480_0004, // SI_PIF_ADDR_RD64B
    0xA480_0010, // SI_PIF_ADDR_WR64B
    0xA480_0018, // SI_STATUS
    // Unmapped / misaligned probes
    0xA460_0001,
    0xA460_0002,
    0xA460_0034,
    0xA480_0008,
    0xA480_001C,
    0xA410_0002,
];

#[derive(Clone, Debug)]
enum FabricOp {
    ReadMmio { addr: u32 },
    WriteMmio { addr: u32, value: u32, commit_dpc: bool },
    PifReadW { offset: usize },
    PifWriteW { offset: usize, value: u32 },
    CartWrite { word: u32, elapsed: u64 },
    ExpireCartWrite { elapsed: u64 },
    Advance { delta: u64 },
    EepromWrite { block: u8, data: [u8; 8] },
    EepromRead { block: u8 },
}

fn edge_u32() -> impl Strategy<Value = u32> {
    prop_oneof![
        3 => any::<u32>(),
        2 => prop_oneof![
            Just(0u32),
            Just(1u32),
            Just(3u32),
            Just(7u32),
            Just(8u32),
            Just(0x7Fu32),
            Just(0x80u32),
            Just(0x3FFu32),
            Just(0xFFF),
            Just(0x1000),
            Just(0x1000_0000),
            Just(0x1000_0001),
            Just(0x0800_0000),
            Just(0x00FF_FFFF),
            Just(0x0100_0007),
            Just(0x7FFF_FFFF),
            Just(0xFFFF_FFFE),
            Just(0xFFFF_FFFF),
        ],
    ]
}

fn mmio_addr_strategy() -> impl Strategy<Value = u32> {
    prop_oneof![
        8 => proptest::sample::select(RCP_MMIO_CANDIDATES),
        1 => (0xA400_0000u32..=0xA480_003Cu32).prop_map(|a| a & !3),
        1 => 0xA400_0000u32..=0xA480_003Cu32,
    ]
}

fn fabric_op_strategy() -> impl Strategy<Value = FabricOp> {
    prop_oneof![
        4 => mmio_addr_strategy().prop_map(|addr| FabricOp::ReadMmio { addr }),
        6 => (mmio_addr_strategy(), edge_u32(), any::<bool>()).prop_map(
            |(addr, value, commit_dpc)| FabricOp::WriteMmio {
                addr,
                value,
                commit_dpc,
            },
        ),
        2 => (0usize..64usize).prop_map(|offset| FabricOp::PifReadW { offset }),
        3 => (0usize..64usize, edge_u32()).prop_map(|(offset, value)| FabricOp::PifWriteW {
            offset,
            value,
        }),
        1 => (edge_u32(), 0u64..=10_000u64).prop_map(|(word, elapsed)| FabricOp::CartWrite {
            word,
            elapsed,
        }),
        1 => (0u64..=10_000u64).prop_map(|elapsed| FabricOp::ExpireCartWrite { elapsed }),
        4 => prop_oneof![
            Just(0u64),
            1u64..=200u64,
            201u64..=50_000u64,
            50_001u64..=2_000_000u64,
        ]
        .prop_map(|delta| FabricOp::Advance { delta }),
        1 => (any::<u8>(), any::<[u8; 8]>()).prop_map(|(block, data)| FabricOp::EepromWrite {
            block,
            data,
        }),
        1 => any::<u8>().prop_map(|block| FabricOp::EepromRead { block }),
    ]
}

fn make_fabric(tv: TvType, eeprom_16k: bool) -> DeviceFabric<InMemoryRom, RcpPiTiming> {
    let mut rom = vec![0xA5u8; ROM_LEN];
    rom[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
    let mut pi_dma = PiDma::new(InMemoryRom::new(rom));
    let save_len = if eeprom_16k { 2048 } else { 512 };
    pi_dma.set_save(Box::new(InMemorySaveStorage::new(save_len)));
    let mut fabric = DeviceFabric::new(pi_dma, RcpPiTiming);
    let _ = fabric.configure_tv_type(tv);
    fabric
}

fn apply_fabric_op(
    fabric: &mut DeviceFabric<InMemoryRom, RcpPiTiming>,
    rdram: &mut Rdram,
    op: &FabricOp,
) {
    match *op {
        FabricOp::ReadMmio { addr } => {
            let _ = fabric.read_mmio(MmioAddr::new(addr));
        }
        FabricOp::WriteMmio {
            addr,
            value,
            commit_dpc,
        } => {
            if let Ok(DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. }) =
                fabric.write_mmio(MmioAddr::new(addr), value)
            {
                if commit_dpc {
                    let _ = fabric.commit_dpc_submission(submission.token);
                } else {
                    let _ = fabric.cancel_dpc_submission(submission.token);
                }
            }
        }
        FabricOp::PifReadW { offset } => {
            let _ = fabric.pif_ram_cpu_read_w(offset);
        }
        FabricOp::PifWriteW { offset, value } => {
            let _ = fabric.pif_ram_cpu_write_w(offset, value);
        }
        FabricOp::CartWrite { word, elapsed } => {
            fabric.post_cart_write(word, Cycles::new(elapsed));
        }
        FabricOp::ExpireCartWrite { elapsed } => {
            fabric.expire_cart_write(Cycles::new(elapsed));
        }
        FabricOp::Advance { delta } => {
            if let Some(target) = fabric.now().checked_add(Cycles::new(delta)) {
                let _ = fabric.advance_to_with_pif(target, rdram, |_now, pif_ram, _pi_dma| {
                    pif_ram[63] = 0;
                });
            }
        }
        FabricOp::EepromWrite { block, data } => {
            let now = Cycles::new(fabric.now().get());
            let _ = fabric.pi_dma_mut().start_eeprom_write(now, block, data);
        }
        FabricOp::EepromRead { block } => {
            let now = Cycles::new(fabric.now().get());
            let _ = fabric.pi_dma_mut().eeprom_read_block(now, block);
        }
    }
}

fn tv_strategy() -> impl Strategy<Value = TvType> {
    prop_oneof![Just(TvType::Ntsc), Just(TvType::Pal), Just(TvType::Mpal)]
}

fn mbc3_gb_rom() -> Vec<u8> {
    let mut rom = vec![0u8; 0x8000];
    rom[0x0147] = 0x10;
    rom[0x0148] = 0x00;
    rom[0x0149] = 0x03;
    rom
}

#[test]
fn pi_domain2_write_during_eeprom_programming_survives_restore() {
    let mut live = make_fabric(TvType::Ntsc, false);
    let mut live_ram = Rdram::new(RDRAM_LEN);
    apply_fabric_op(
        &mut live,
        &mut live_ram,
        &FabricOp::WriteMmio {
            addr: 0xA460_0004,
            value: 0x0800_0000,
            commit_dpc: false,
        },
    );
    let mut wire = Vec::new();
    live.save_state().encode(&mut wire);
    let mut restored = make_fabric(TvType::Ntsc, false);
    restored.load_state(DeviceFabricState::decode(&mut StateReader::new(&wire)).unwrap());
    let mut restored_ram = Rdram::new(RDRAM_LEN);

    for op in [
        FabricOp::EepromWrite {
            block: 0,
            data: [0; 8],
        },
        FabricOp::WriteMmio {
            addr: 0xA460_0008,
            value: 0x1000_0000,
            commit_dpc: false,
        },
        FabricOp::Advance { delta: 29 },
    ] {
        apply_fabric_op(&mut live, &mut live_ram, &op);
        apply_fabric_op(&mut restored, &mut restored_ram, &op);
        assert_eq!(live.snapshot(), restored.snapshot());
    }
    for fabric in [&mut live, &mut restored] {
        assert!(fabric.interrupt_pending(fn64_runtime::device::InterruptSource::Pi));
        let pending = fabric.pi_dma().pending_eeprom_write_snapshot().unwrap();
        let mut bytes = [0; 8];
        fabric.pi_dma_mut().save_read_into(0, &mut bytes);
        assert_eq!(bytes, [0xff; 8]);
        assert_eq!(
            fabric
                .pi_dma_mut()
                .eeprom_read_block(pending.ready_at, 0)
                .unwrap(),
            [0; 8]
        );
    }
    assert_eq!(
        live_ram.read_bytes(0, RDRAM_LEN),
        restored_ram.read_bytes(0, RDRAM_LEN)
    );
}

#[test]
fn eeprom_capacity_does_not_limit_or_populate_pi_domain2() {
    for large in [false, true] {
        let mut fabric = make_fabric(TvType::Ntsc, large);
        let dma = fabric.pi_dma_mut();
        dma.sram_write_from(0x20, &[0x55; 4]);
        let mut bytes = [0; 4];
        dma.save_read_into(0x20, &mut bytes);
        assert_eq!(bytes, [0xff; 4]);
        dma.sram_read_into(0x20, &mut bytes);
        assert_eq!(bytes, [0, 0x20, 0, 0x22]);

        for reg in [0xA460_0008, 0xA460_000C] {
            let mut fabric = make_fabric(TvType::Ntsc, large);
            let _ = fabric
                .write_mmio(MmioAddr::new(0xA460_0004), 0x0800_0000)
                .unwrap();
            let _ = fabric.write_mmio(MmioAddr::new(reg), 4095).unwrap();
            assert!(fabric.pending_pi_request().is_some());
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        cases: 256,
        ..ProptestConfig::default()
    })]

    /// Randomized 32-bit reads/writes across PI, SI, SP, DP, AI, VI, MI, RI,
    /// direct PIF RAM writes, cart write latches, and time advances on
    /// `DeviceFabric` must not trigger any new host panic.
    #[test]
    fn device_fabric_random_mmio_and_advance_never_panics(
        tv in tv_strategy(),
        eeprom_16k in any::<bool>(),
        ops in prop::collection::vec(fabric_op_strategy(), 1..=48),
    ) {
        let mut fabric = make_fabric(tv, eeprom_16k);
        let mut rdram = Rdram::new(RDRAM_LEN);
        for op in &ops {
            let res = catch_unwind(AssertUnwindSafe(|| {
                apply_fabric_op(&mut fabric, &mut rdram, op);
                let _ = fabric.snapshot();
                let _ = fabric.save_blocker();
            }));
            if res.is_err() {
                check_known_pending(res, KNOWN_PENDING_FABRIC_PANICS, "DeviceFabric")?;
                break;
            }
            if fabric.save_blocker().is_some() {
                break;
            }
        }
    }

    /// Mid-transfer `DeviceFabric` save/restore round-trip through binary
    /// `StateCodec` must succeed whenever `save_blocker()` is `None`, and
    /// subsequent identical operations must yield identical snapshots.
    #[test]
    fn device_fabric_mid_transfer_save_restore_roundtrip(
        tv in tv_strategy(),
        eeprom_16k in any::<bool>(),
        prefix in prop::collection::vec(fabric_op_strategy(), 1..=24),
        suffix in prop::collection::vec(fabric_op_strategy(), 1..=16),
    ) {
        let mut live = make_fabric(tv, eeprom_16k);
        let mut live_rdram = Rdram::new(RDRAM_LEN);
        let mut prefix_panicked = false;
        for op in &prefix {
            let res = catch_unwind(AssertUnwindSafe(|| {
                apply_fabric_op(&mut live, &mut live_rdram, op);
            }));
            if res.is_err() {
                check_known_pending(res, KNOWN_PENDING_FABRIC_PANICS, "DeviceFabric prefix")?;
                prefix_panicked = true;
                break;
            }
        }
        if prefix_panicked || live.save_blocker().is_some() {
            return Ok(());
        }

        let saved = live.save_state();
        let mut wire = Vec::new();
        saved.encode(&mut wire);
        let mut reader = StateReader::new(&wire);
        let decoded = DeviceFabricState::decode(&mut reader)
            .expect("encoded DeviceFabricState must decode cleanly");
        reader.finish().expect("no trailing bytes after DeviceFabricState");

        let mut restored = make_fabric(tv, eeprom_16k);
        prop_assert!(restored.accepts_cartridge_save(&decoded.cartridge));
        restored.load_state(decoded);
        let mut restored_rdram = Rdram::new(RDRAM_LEN);
        restored_rdram.write_bytes(0, live_rdram.read_bytes(0, RDRAM_LEN));

        prop_assert_eq!(live.snapshot(), restored.snapshot());

        for op in &suffix {
            let r_live = catch_unwind(AssertUnwindSafe(|| {
                apply_fabric_op(&mut live, &mut live_rdram, op);
            }));
            let r_restored = catch_unwind(AssertUnwindSafe(|| {
                apply_fabric_op(&mut restored, &mut restored_rdram, op);
            }));
            prop_assert_eq!(r_live.is_ok(), r_restored.is_ok());
            if r_live.is_err() {
                check_known_pending(r_live, KNOWN_PENDING_FABRIC_PANICS, "live suffix")?;
                check_known_pending(r_restored, KNOWN_PENDING_FABRIC_PANICS, "restored suffix")?;
                return Ok(());
            }
        }
        prop_assert_eq!(live.snapshot(), restored.snapshot());
        prop_assert_eq!(
            live_rdram.read_bytes(0, RDRAM_LEN),
            restored_rdram.read_bytes(0, RDRAM_LEN)
        );
    }

    /// `MmioSpace` standalone reads and writes across all RCP hardware offsets.
    #[test]
    fn mmio_space_reads_and_writes_across_all_blocks(
        ops in prop::collection::vec(
            (proptest::sample::select(RCP_MMIO_CANDIDATES), any::<bool>(), edge_u32()),
            1..=16,
        )
    ) {
        let mut mmio = MmioSpace::new();
        for (addr, is_write, value) in ops {
            let offset = RdramAddr::from_gpr(addr as i32 as u64).offset();
            if offset < RDRAM_MMIO_WINDOW_START {
                continue;
            }
            let win_off = offset - RDRAM_MMIO_WINDOW_START;
            let res = catch_unwind(AssertUnwindSafe(|| {
                if is_write {
                    mmio.write_w(win_off, value);
                } else {
                    let _ = mmio.read_w(win_off);
                }
            }));
            check_known_pending(res, KNOWN_PENDING_MMIO_SPACE_PANICS, "MmioSpace")?;
        }
    }

    /// `ControllerPak` raw 32-byte reads/writes across `0x0000..=0xFFFF`
    /// (including upper-half `0x8000+` bank-switch and nonuniform payloads)
    /// across 1-, 2-, 3-, and 4-bank paks must never panic.
    #[test]
    fn controller_pak_raw_block_and_upper_half_boundary(
        bank_count in prop_oneof![Just(1u8), Just(2u8), Just(3u8), Just(4u8)],
        ops in prop::collection::vec(
            (any::<bool>(), any::<u16>(), any::<[u8; 32]>()),
            1..=24,
        )
    ) {
        let banks = ControllerPakBankCount::new(bank_count).expect("valid bank count");
        let mut pak = ControllerPak::with_bank_count(banks);
        let mut buf = [0u8; 32];
        for (is_write, raw_addr, payload) in ops {
            let addr = usize::from(raw_addr);
            if is_write {
                let _ = pak.raw_write_block(addr, &payload);
            } else {
                let _ = pak.raw_read_block(addr, &mut buf);
            }
        }
        let _ = pak.notes_are_consistent();
        let _ = pak.free_bytes();
        let _ = pak.check_and_repair();
    }

    /// `TransferPak` reads and writes across `0x0000..=0xFFFF` (with and
    /// without a Game Boy cartridge) and monotonic clock advances.
    #[test]
    fn transfer_pak_boundary_reads_writes_and_rtc(
        with_cart in any::<bool>(),
        ops in prop::collection::vec(
            (
                any::<bool>(),
                (0u16..=0x07FFu16).prop_map(|block| block << 5),
                any::<[u8; 32]>(),
                0u64..=100_000u64,
            ),
            1..=16,
        )
    ) {
        let mut tpak = TransferPak::new();
        if with_cart {
            tpak.insert_cartridge(mbc3_gb_rom(), None)
                .expect("valid MBC3 test ROM");
        }
        let mut now = 0u64;
        let mut buf = [0u8; 32];
        for (is_write, addr, payload, dt) in ops {
            now = now.saturating_add(dt);
            tpak.advance_to(Cycles::new(now));
            let res = catch_unwind(AssertUnwindSafe(|| {
                if is_write {
                    tpak.write_block(addr, &payload);
                } else {
                    tpak.read_block(addr, &mut buf);
                }
            }));
            if res.is_err() {
                check_known_pending(res, KNOWN_PENDING_TRANSFER_PAK_PANICS, "TransferPak")?;
                break;
            }
        }
    }

    /// `PiDma` EEPROM busy reads, overlapping writes, and out-of-range block
    /// numbers across 4K and 16K EEPROM devices must never panic.
    #[test]
    fn eeprom_busy_reads_overlapping_writes_never_panic(
        eeprom_16k in any::<bool>(),
        ops in prop::collection::vec(
            (any::<bool>(), any::<u8>(), any::<[u8; 8]>(), 0u64..=2_000_000u64),
            1..=32,
        )
    ) {
        let mut pi_dma = PiDma::new(InMemoryRom::new(vec![0u8; 0x1000]));
        pi_dma.set_save(Box::new(InMemorySaveStorage::new(if eeprom_16k { 2048 } else { 512 })));
        let mut now = 0u64;
        for (is_write, block, data, dt) in ops {
            now = now.saturating_add(dt);
            let t = Cycles::new(now);
            let _ = pi_dma.eeprom_status(t);
            if is_write {
                let _ = pi_dma.start_eeprom_write(t, block, data);
            } else {
                let _ = pi_dma.eeprom_read_block(t, block);
            }
        }
        pi_dma.advance_eeprom_to(Cycles::new(now.saturating_add(10_000_000)));
        let _ = pi_dma.save_snapshot_bytes();
    }
}
