use super::*;
use crate::state_codec::{decode_state, encode_state};

#[test]
fn register_coverage_diagnostic_memories_are_gated_masked_and_restored() {
    let mut f = fabric();
    f.write_mmio(SP_IBIST_REG, 2).unwrap();
    f.write_mmio(DPS_TBIST_REG, 1).unwrap();
    f.write_mmio(DPS_BUFTEST_DATA_REG, 33).unwrap();
    f.write_mmio(VI_STAGED_DATA_REG, 44).unwrap();
    f.write_mmio(DPS_TEST_MODE_REG, 1).unwrap();
    f.write_mmio(VI_STATUS_REG, 0x880).unwrap();
    assert_eq!(f.read_mmio(DPS_BUFTEST_DATA_REG), Ok(0));
    assert_eq!(f.read_mmio(VI_STAGED_DATA_REG), Ok(0));
    for i in 0..128 {
        f.write_mmio(DPS_BUFTEST_ADDR_REG, i + 128).unwrap();
        f.write_mmio(DPS_BUFTEST_DATA_REG, 0xffff_0000 | i).unwrap();
        f.write_mmio(VI_TEST_ADDR_REG, i + 256).unwrap();
        f.write_mmio(VI_STAGED_DATA_REG, 0x1234_0000 | i).unwrap();
    }
    let saved = encode_state(&f.save_state());
    let mut restored = fabric();
    restored.load_state(decode_state(&saved).unwrap());
    assert_eq!(restored.read_mmio(SP_IBIST_REG), Ok(4));
    assert_eq!(restored.read_mmio(DPS_TBIST_REG), Ok(1));
    assert_eq!(restored.read_mmio(DPS_BUFTEST_ADDR_REG), Ok(127));
    assert_eq!(restored.read_mmio(VI_TEST_ADDR_REG), Ok(127));
    for i in 0..128 {
        restored.write_mmio(DPS_BUFTEST_ADDR_REG, i).unwrap();
        restored.write_mmio(VI_TEST_ADDR_REG, i).unwrap();
        let span = match i % 4 {
            2 => i,
            3 => 0,
            _ => 0xffff_0000 | i,
        };
        assert_eq!(restored.read_mmio(DPS_BUFTEST_DATA_REG), Ok(span));
        assert_eq!(restored.read_mmio(VI_STAGED_DATA_REG), Ok(0x1234_0000 | i));
    }
}

#[test]
fn register_coverage_si_word_transfer_restores_ownership_and_interrupt() {
    let mut f = fabric();
    f.write_mmio(SI_DRAM_ADDR_REG, 0x100).unwrap();
    f.pif_ram_cpu_read_w(12);
    f.write_mmio(SI_PIF_ADDR_WR4B_REG, 0x1234_5678).unwrap();
    let deadline = f.next_deadline().unwrap();
    let mut restored = fabric();
    restored.load_state(decode_state(&encode_state(&f.save_state())).unwrap());
    assert_eq!(restored.read_mmio(SI_PIF_ADDR_RD4B_REG), Ok(0x1234_5678));
    assert_eq!(restored.si_status(), 3);
    for port in [
        SI_PIF_ADDR_WR4B_REG,
        SI_PIF_ADDR_RD4B_REG,
        SI_PIF_ADDR_WR64B_REG,
    ] {
        assert_eq!(restored.write_mmio(port, 7), Err(DeviceFault::SiBusy));
    }
    assert_eq!(restored.si_status(), 11);
    let mut ram = Rdram::new(64);
    let events = restored.advance_to(deadline, &mut ram).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(restored.si_status(), 0x1008);
    restored.write_mmio(SI_STATUS_REG, 0).unwrap();
    assert_eq!(restored.read_mmio(SI_DRAM_ADDR_REG), Ok(0x100));
    assert_eq!(&restored.pif_ram()[12..16], &0x1234_5678u32.to_be_bytes());
    restored.pif_ram[12] = 0xab;
    restored.write_mmio(SI_PIF_ADDR_RD4B_REG, u32::MAX).unwrap();
    assert_eq!(restored.read_mmio(SI_PIF_ADDR_WR4B_REG), Ok(0xab34_5678));
    assert_eq!(restored.si_status(), 8);
    assert_eq!(restored.next_deadline(), None);
}

#[test]
fn register_coverage_pi_dma_residue_round_trips_separately_from_busy() {
    let mut f = fabric();
    let mut ram = Rdram::new(64);
    f.write_mmio(PI_CART_ADDR_REG, 0x1000_0010).unwrap();
    f.write_mmio(PI_WR_LEN_REG, 3).unwrap();
    assert_eq!(f.read_mmio(PI_BUS_DATA_REG), Ok(0));
    f.advance_to(f.next_deadline().unwrap(), &mut ram).unwrap();
    let mut restored = fabric();
    restored.load_state(decode_state(&encode_state(&f.save_state())).unwrap());
    for addr in [PI_BUS_DATA_REG, PI_BUS_DATA_ALIAS_REG] {
        restored.write_mmio(addr, 42).unwrap();
        assert_eq!(restored.read_mmio(addr), Ok(0xbeef_beef));
    }
    assert_eq!(restored.read_mmio(PI_STATUS_REG), Ok(PI_STATUS_INTERRUPT));
    assert!(matches!(
        restored.read_mmio(MmioAddr::new(0xa460_003c)),
        Err(DeviceFault::UnmodeledMmioRead { .. })
    ));
}

#[test]
fn register_coverage_mirrors_reach_one_live_bank() {
    let mut f = fabric();
    for addr in [0xa410_002c, 0xa41f_ffec] {
        f.write_mmio(MmioAddr::new(addr), 8).unwrap();
        assert_ne!(f.read_mmio(DPC_STATUS_REG).unwrap() & DPC_STATUS_FREEZE, 0);
        f.write_mmio(DPC_STATUS_REG, 4).unwrap();
        assert_eq!(
            f.read_mmio(MmioAddr::new(addr)).unwrap() & DPC_STATUS_FREEZE,
            0
        );
    }
    for i in (0..32).step_by(4) {
        assert_eq!(
            f.read_mmio(MmioAddr::new(0xa410_0000 + i)),
            f.read_mmio(MmioAddr::new(0xa41f_ffe0 + i))
        );
    }
    f.write_mmio(MmioAddr::new(0xa430_001c), 2).unwrap();
    assert_eq!(f.read_mmio(MI_INTR_MASK_REG), Ok(1));
    f.raise_interrupt(InterruptSource::Sp);
    assert_eq!(f.read_mmio(MmioAddr::new(0xa43f_fff8)), Ok(1));
    f.write_mmio(MmioAddr::new(0xa430_0014), 0).unwrap();
    assert_eq!(f.read_mmio(MmioAddr::new(0xa430_0004)), Ok(0x0202_0102));
}
