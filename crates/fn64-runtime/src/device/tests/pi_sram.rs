use super::*;
use crate::save::{InMemorySaveStorage, SaveType};
use crate::state_codec::{decode_state, encode_state};

const SRAM: u32 = 0x0800_0000;

fn with_sram() -> DeviceFabric<InMemoryRom, TestTiming> {
    let mut pi = fabric();
    pi.pi_dma_mut()
        .set_save(Box::new(InMemorySaveStorage::for_device(
            SaveType::SramBanked,
        )));
    pi
}

#[test]
fn addresses_count_bus_halfwords_and_aligned_rdram_words_at_completion() {
    for (dram, len, cart_step, dram_end) in [
        (0x20, 1, 2, 0x28),
        (0x22, 8, 8, 0x28),
        (0x24, 9, 10, 0x30),
        (0x26, 16, 16, 0x30),
        (0x7fe, 3, 4, 0x808),
        (0x7f8, 129, 130, 0x880),
        (0x10, 2049, 2050, 0x818),
    ] {
        let mut pi = with_sram();
        let mut ram = Rdram::new(0x1000);
        pi.write_mmio(PI_DRAM_ADDR_REG, dram | 1).unwrap();
        pi.write_mmio(PI_CART_ADDR_REG, SRAM | 1).unwrap();
        pi.write_mmio(PI_RD_LEN_REG, len - 1).unwrap();
        pi.advance_to(at(11), &mut ram).unwrap();
        assert_eq!(pi.read_mmio(PI_CART_ADDR_REG).unwrap(), SRAM);
        assert_eq!(pi.read_mmio(PI_DRAM_ADDR_REG).unwrap(), dram);
        let done = pi.advance_to(at(12), &mut ram).unwrap();
        assert!(matches!(&done[..], [DeviceNotification::PiDmaComplete(d)] if d.len == len));
        assert_eq!(pi.read_mmio(PI_CART_ADDR_REG).unwrap(), SRAM + cart_step);
        assert_eq!(pi.read_mmio(PI_DRAM_ADDR_REG).unwrap(), dram_end);
        assert_eq!(pi.read_mmio(PI_STATUS_REG).unwrap(), PI_STATUS_INTERRUPT);
    }
}

#[test]
fn length_only_continuation_wraps_the_chip_but_keeps_the_bus_address() {
    let mut pi = with_sram();
    let mut ram = Rdram::new(0x100);
    let size = SaveType::SramBanked.byte_len() as u32;
    ram.dma_write_bytes(0x20, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    pi.write_mmio(PI_DRAM_ADDR_REG, 0x20).unwrap();
    pi.write_mmio(PI_CART_ADDR_REG, SRAM + size - 2).unwrap();
    pi.write_mmio(PI_RD_LEN_REG, 2).unwrap();
    pi.advance_to(at(12), &mut ram).unwrap();
    assert_eq!(pi.read_mmio(PI_CART_ADDR_REG).unwrap(), SRAM + size + 2);
    assert_eq!(pi.read_mmio(PI_DRAM_ADDR_REG).unwrap(), 0x28);
    pi.write_mmio(PI_RD_LEN_REG, 0).unwrap();
    pi.advance_to(at(24), &mut ram).unwrap();
    assert_eq!(pi.read_mmio(PI_CART_ADDR_REG).unwrap(), SRAM + size + 4);
    assert_eq!(pi.read_mmio(PI_DRAM_ADDR_REG).unwrap(), 0x30);

    pi.write_mmio(PI_DRAM_ADDR_REG, 0x40).unwrap();
    pi.write_mmio(PI_CART_ADDR_REG, SRAM + size - 2).unwrap();
    pi.write_mmio(PI_WR_LEN_REG, 5).unwrap();
    pi.advance_to(at(36), &mut ram).unwrap();
    assert_eq!(pi.read_mmio(PI_CART_ADDR_REG).unwrap(), SRAM + size + 4);
    assert_eq!(pi.read_mmio(PI_DRAM_ADDR_REG).unwrap(), 0x48);
    assert_eq!(ram.dma_read_bytes_flat(0x40, 6), [1, 2, 3, 4, 9, 10]);
}

#[test]
fn misaligned_write_uses_the_previous_dma_buffer_even_after_restore() {
    let mut pi = with_sram();
    let mut ram = Rdram::new(0x100);
    pi.write_mmio(PI_CART_ADDR_REG, 0x1000_0008).unwrap();
    pi.write_mmio(PI_WR_LEN_REG, 127).unwrap();
    pi.advance_to(at(12), &mut ram).unwrap();
    let mut restored = with_sram();
    restored.load_state(decode_state(&encode_state(&pi.save_state())).unwrap());

    ram.dma_write_bytes(0x24, &[1, 2, 3, 4, 5, 6, 7, 8]);
    restored.write_mmio(PI_DRAM_ADDR_REG, 0x24).unwrap();
    restored.write_mmio(PI_CART_ADDR_REG, SRAM).unwrap();
    restored.write_mmio(PI_RD_LEN_REG, 7).unwrap();
    restored.advance_to(at(24), &mut ram).unwrap();
    let mut bytes = [0; 8];
    restored.pi_dma_mut().sram_read_into(0, &mut bytes);
    assert_eq!(bytes, [1, 2, 3, 4, 0xde, 0xad, 0xbe, 0xef]);
}

#[test]
fn last_cart_halfword_wraps_the_register_in_both_directions() {
    for reg in [PI_RD_LEN_REG, PI_WR_LEN_REG] {
        let mut pi = fabric();
        let mut ram = Rdram::new(8);
        pi.write_mmio(PI_CART_ADDR_REG, u32::MAX).unwrap();
        pi.write_mmio(reg, 0).unwrap();
        pi.advance_to(at(12), &mut ram).unwrap();
        assert_eq!(pi.read_mmio(PI_CART_ADDR_REG).unwrap(), 0);
        assert_eq!(pi.read_mmio(PI_DRAM_ADDR_REG).unwrap(), 8);
    }
}

#[test]
fn a_short_source_allocation_must_cover_the_whole_word() {
    let mut pi = with_sram();
    pi.write_mmio(PI_CART_ADDR_REG, SRAM).unwrap();
    pi.write_mmio(PI_DRAM_ADDR_REG, 0x22).unwrap();
    assert_eq!(
        pi.write_pi_length(DmaDirection::FromRdram, 0, 0x24)
            .unwrap(),
        None
    );
    assert_eq!(pi.read_mmio(PI_STATUS_REG).unwrap(), PI_STATUS_ERROR);
    assert_eq!(pi.next_deadline(), None);
    assert_eq!(pi.read_mmio(PI_CART_ADDR_REG).unwrap(), SRAM);
    assert_eq!(pi.read_mmio(PI_DRAM_ADDR_REG).unwrap(), 0x22);
}

#[test]
fn a_page_cut_realigns_the_source_before_the_next_block() {
    let mut pi = with_sram();
    let mut ram = Rdram::new(0x1000);
    ram.dma_write_bytes(0x7fe, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    pi.write_mmio(PI_CART_ADDR_REG, SRAM).unwrap();
    pi.write_mmio(PI_DRAM_ADDR_REG, 0x7fe).unwrap();
    pi.write_mmio(PI_RD_LEN_REG, 8).unwrap();
    pi.advance_to(at(12), &mut ram).unwrap();
    let mut bytes = [0; 10];
    pi.pi_dma_mut().sram_read_into(0, &mut bytes);
    assert_eq!(bytes, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    assert_eq!(pi.read_mmio(PI_CART_ADDR_REG).unwrap(), SRAM + 10);
    assert_eq!(pi.read_mmio(PI_DRAM_ADDR_REG).unwrap(), 0x808);
}
