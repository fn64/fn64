//! Raw cartridge reads land block by block.

use super::*;
use crate::state_codec::{decode_state, encode_state};

/// What a retail header programs.
const RETAIL: PiDomainTiming =
    PiDomainTiming { latency: 0x40, pulse_width: 0x12, page_size: 7, release: 3 };
const ROM_LEN: u32 = 0x3000;
const CART: u32 = 0x40;
const DRAM: u32 = 0x5c0;

fn byte(rom: u32) -> u8 {
    (rom.wrapping_mul(7) >> 3) as u8 ^ rom as u8 | 1
}

fn cartridge() -> DeviceFabric<InMemoryRom, RcpPiTiming> {
    let rom = (0..ROM_LEN).map(byte).collect();
    let mut fabric = DeviceFabric::new(PiDma::new(InMemoryRom::new(rom)), RcpPiTiming);
    fabric.set_pi_domain_timing(PiDomain::Domain1, RETAIL);
    fabric
}

fn start(fabric: &mut DeviceFabric<InMemoryRom, RcpPiTiming>, dram: u32, cart: u32, len: u32) {
    fabric.write_mmio(PI_DRAM_ADDR_REG, dram).unwrap();
    fabric.write_mmio(PI_CART_ADDR_REG, 0x1000_0000 + cart).unwrap();
    fabric.write_mmio(PI_WR_LEN_REG, len - 1).unwrap();
}

/// How many bytes from `DRAM` on hold the cartridge's, with nothing behind them.
fn landed(rdram: &Rdram) -> u32 {
    let read = |i: u32| rdram.read_bu(RdramAddr::from_offset(DRAM + i));
    let count = (0..0x200).take_while(|&i| read(i) == byte(CART + i)).count() as u32;
    assert!((count..0x200).all(|i| read(i) == 0), "bytes behind {count:#x}");
    count
}

fn count(fabric: &DeviceFabric<InMemoryRom, RcpPiTiming>, kind: DeviceTraceKind) -> usize {
    fabric.trace().iter().filter(|event| event.kind == kind).count()
}

const RAISED: DeviceTraceKind = DeviceTraceKind::MiInterruptRaised(InterruptSource::Pi);

#[test]
fn a_raw_cartridge_read_lands_in_blocks_and_completes_once() {
    let mut fabric = cartridge();
    let mut rdram = Rdram::new(0x1000);
    start(&mut fabric, DRAM, CART, 400);
    let request = fabric.pending_pi_request().unwrap();
    let before = fabric.snapshot();

    for (lands_at, bytes) in [(2_369, 128), (4_919, 256), (7_319, 384)] {
        assert_eq!(fabric.next_deadline(), Some(at(lands_at)));
        assert!(fabric.advance_to(at(lands_at - 1), &mut rdram).unwrap().is_empty());
        assert_eq!(landed(&rdram), bytes - 128);
        assert!(fabric.advance_to(at(lands_at), &mut rdram).unwrap().is_empty());
        assert_eq!(landed(&rdram), bytes);

        assert_eq!(fabric.read_mmio(PI_STATUS_REG).unwrap(), PI_STATUS_DMA_BUSY);
        assert!(!fabric.interrupt_pending(InterruptSource::Pi));
        assert_eq!(fabric.snapshot().pi_dram_addr, before.pi_dram_addr);
        assert_eq!(fabric.snapshot().pi_cart_addr, before.pi_cart_addr);
        assert_eq!(count(&fabric, DeviceTraceKind::PiBytesCommitted(request)), 0);
    }

    assert_eq!(fabric.next_deadline(), Some(at(7_619)));
    let done = fabric.advance_to(at(7_619), &mut rdram).unwrap();
    assert_eq!(done, [DeviceNotification::PiDmaComplete(request.completion())]);
    assert_eq!(landed(&rdram), 400);
    assert_eq!(fabric.read_mmio(PI_STATUS_REG).unwrap(), PI_STATUS_INTERRUPT);
    assert_eq!(count(&fabric, RAISED), 1);
    assert_eq!(count(&fabric, DeviceTraceKind::PiBytesCommitted(request)), 1);
    assert_eq!(fabric.next_deadline(), None);
}

/// PI_STATUS bit 0 stops the transfer wherever it is. What landed stays.
#[test]
fn a_reset_keeps_the_landed_blocks_and_drops_the_rest() {
    for (reset_at, kept) in [(0, 0), (2_368, 0), (2_369, 128), (4_918, 128), (7_618, 384)] {
        let mut fabric = cartridge();
        let mut rdram = Rdram::new(0x1000);
        start(&mut fabric, DRAM, CART, 400);
        let request = fabric.pending_pi_request().unwrap();
        fabric.advance_to(at(reset_at), &mut rdram).unwrap();
        fabric.write_mmio(PI_STATUS_REG, 0b01).unwrap();
        assert_eq!(fabric.read_mmio(PI_STATUS_REG).unwrap(), 0);

        assert!(fabric.advance_to(at(20_000), &mut rdram).unwrap().is_empty());
        assert_eq!(landed(&rdram), kept, "reset at {reset_at}");
        assert_eq!(count(&fabric, RAISED), 0);
        assert_eq!(count(&fabric, DeviceTraceKind::PiBytesCommitted(request)), 0);
        assert_eq!(fabric.next_deadline(), None);

        // The next transfer is not disturbed.
        start(&mut fabric, DRAM, CART, 400);
        fabric.advance_to(at(27_618), &mut rdram).unwrap();
        assert_eq!(count(&fabric, RAISED), 0);
        fabric.advance_to(at(27_619), &mut rdram).unwrap();
        assert_eq!(landed(&rdram), 400);
        assert_eq!(count(&fabric, RAISED), 1);
    }
}

/// A reset transfer's event is still scheduled when the next transfer starts.
#[test]
fn a_transfer_started_right_after_a_reset_lands_on_its_own_times() {
    let mut fabric = cartridge();
    let mut rdram = Rdram::new(0x1000);
    start(&mut fabric, 0x100, 0x1000, 400);
    fabric.advance_to(at(2_400), &mut rdram).unwrap();
    fabric.write_mmio(PI_STATUS_REG, 0b01).unwrap();
    start(&mut fabric, DRAM, CART, 400);
    fabric.advance_to(at(2_400 + 2_368), &mut rdram).unwrap();
    assert_eq!(landed(&rdram), 0);
    fabric.advance_to(at(2_400 + 2_369), &mut rdram).unwrap();
    assert_eq!(landed(&rdram), 128);
    assert_eq!(rdram.read_bu(RdramAddr::from_offset(0x100 + 128)), 0);
    assert_eq!(fabric.advance_to(at(2_400 + 7_619), &mut rdram).unwrap().len(), 1);
    assert_eq!(landed(&rdram), 400);
}

#[test]
fn a_guest_write_into_a_landed_block_survives_completion() {
    let mut fabric = cartridge();
    let mut rdram = Rdram::new(0x1000);
    start(&mut fabric, DRAM, CART, 400);
    fabric.advance_to(at(3_000), &mut rdram).unwrap();
    rdram.write_w(RdramAddr::from_offset(DRAM), 0x1234_5678);
    rdram.write_w(RdramAddr::from_offset(DRAM + 128), 0x1234_5678);
    fabric.advance_to(at(7_619), &mut rdram).unwrap();
    assert_eq!(rdram.read_w(RdramAddr::from_offset(DRAM)), 0x1234_5678);
    assert_eq!(rdram.read_bu(RdramAddr::from_offset(DRAM + 128)), byte(CART + 128));
}

/// The shim path moves a transfer whole, so it is the reference for what the
/// blocks add up to: memory, registers, trace and completion time.
#[test]
fn the_blocks_add_up_to_the_whole_transfer() {
    let cases = (0..64).flat_map(|dram| [1, 2, 9, 125, 127, 128, 129, 255, 400, 2_300].map(|len| (dram * 2, len)));
    for (dram, len) in cases {
        for page in [0x700, 0x7c0] {
            for timing in [RETAIL, PiDomainTiming::default()] {
                let dram = page + dram;
                let run = |raw: bool| {
                    let mut fabric = cartridge();
                    let mut rdram = Rdram::new(0x2000);
                    fabric.set_pi_domain_timing(PiDomain::Domain1, timing);
                    if raw {
                        start(&mut fabric, dram, 0x1ac, len);
                    } else {
                        fabric
                            .start_pi_dma(PiDmaRequest {
                                direction: DmaDirection::ToRdram,
                                dram_addr: RdramAddr::from_offset(dram),
                                device: PiDeviceAddress::RomOffset(0x1ac),
                                len,
                            })
                            .unwrap();
                    }
                    fabric.advance_to(at(1_000_000), &mut rdram).unwrap();
                    let bytes: Vec<u8> =
                        (0..0x2000).map(|i| rdram.read_bu(RdramAddr::from_offset(i))).collect();
                    (bytes, fabric.snapshot(), fabric.trace().to_vec())
                };
                assert!(run(true) == run(false), "{len:#x} bytes to {dram:#x}, {timing:?}");
            }
        }
    }
}

/// The completion equation charges a partial cartridge page more than a full
/// one, so with a fast bus it can name an earlier time for a longer transfer.
#[test]
fn blocks_land_in_order_and_never_after_completion() {
    for timing in [RETAIL, PiDomainTiming { page_size: 9, ..Default::default() }, PiDomainTiming::default()] {
        for cart in [0, 0x1ac] {
            let mut fabric = cartridge();
            let mut rdram = Rdram::new(0x4000);
            fabric.set_pi_domain_timing(PiDomain::Domain1, timing);
            start(&mut fabric, 0x100, cart, 0x2000);
            let request = fabric.pending_pi_request().unwrap();
            let whole = RcpPiTiming.completion_latency(request, timing).get();
            let mut before = (0, 0);
            loop {
                let next = fabric.next_deadline().unwrap();
                let done = fabric.advance_to(next, &mut rdram).unwrap();
                if !done.is_empty() {
                    assert_eq!(next, at(whole));
                    break;
                }
                let blocks = fabric.evidence_snapshot().pending_pi.unwrap().blocks.unwrap();
                assert!(before.0 < next.get() && before.1 < blocks.landed && next.get() < whole);
                assert_eq!(blocks.landed % 128, 0);
                before = (next.get(), blocks.landed);
            }
            assert_eq!(rdram.read_bu(RdramAddr::from_offset(0x20ff)), byte(cart + 0x1fff));
        }
    }
}

#[test]
fn the_bus_timing_of_a_transfer_is_the_one_it_started_with() {
    let mut fabric = cartridge();
    let mut rdram = Rdram::new(0x1000);
    start(&mut fabric, DRAM, CART, 400);
    fabric.advance_to(at(2_369), &mut rdram).unwrap();
    fabric.set_pi_domain_timing(PiDomain::Domain1, PiDomainTiming::default());
    fabric.advance_to(at(4_918), &mut rdram).unwrap();
    assert_eq!(landed(&rdram), 128);
    assert_eq!(fabric.next_deadline(), Some(at(4_919)));
}

#[test]
fn a_save_state_resumes_between_two_blocks() {
    let mut saved = cartridge();
    let mut rdram = Rdram::new(0x1000);
    start(&mut saved, DRAM, CART, 400);
    saved.advance_to(at(3_000), &mut rdram).unwrap();

    let mut loaded = cartridge();
    loaded.load_state(decode_state(&encode_state(&saved.save_state())).unwrap());
    assert_eq!(loaded.evidence_snapshot(), saved.evidence_snapshot());
    // Memory travels apart from the fabric. Zeroes show what lands from here on.
    let mut rest = Rdram::new(0x1000);
    assert_eq!(loaded.advance_to(at(7_619), &mut rest).unwrap().len(), 1);
    assert_eq!(rest.read_bu(RdramAddr::from_offset(DRAM + 127)), 0);
    for i in 128..400 {
        assert_eq!(rest.read_bu(RdramAddr::from_offset(DRAM + i)), byte(CART + i));
    }
}

/// A save chip or FlashRAM controller answers one access, at its end.
#[test]
fn a_save_domain_read_still_lands_whole() {
    let mut fabric = cartridge();
    let sram = crate::save::InMemorySaveStorage::for_device(crate::save::SaveType::SramBanked);
    fabric.pi_dma_mut().set_save(Box::new(sram));
    fabric.pi_dma_mut().save_write_from(0, &[0x5a; 400]);
    let mut rdram = Rdram::new(0x1000);
    fabric.write_mmio(PI_DRAM_ADDR_REG, DRAM).unwrap();
    fabric.write_mmio(PI_CART_ADDR_REG, 0x0800_0000).unwrap();
    fabric.write_mmio(PI_WR_LEN_REG, 399).unwrap();
    assert_eq!(fabric.evidence_snapshot().pending_pi.unwrap().blocks, None);
    let done = fabric.next_deadline().unwrap();
    fabric.advance_to(at(done.get() - 1), &mut rdram).unwrap();
    assert_eq!(landed(&rdram), 0);
    assert_eq!(fabric.advance_to(done, &mut rdram).unwrap().len(), 1);
    assert_eq!(rdram.read_bu(RdramAddr::from_offset(DRAM + 399)), 0x5a);
    assert_eq!(fabric.pi_dma().save_operations().len(), 1);
}
