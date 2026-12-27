use super::*;
use crate::device::si_timing::{master_cycles_from_us, SI_DMA_BASE_CYCLES};

fn pad_read_frame(channels: usize) -> [u8; 64] {
    let mut frame = [0u8; 64];
    let mut cursor = 0usize;
    for _ in 0..channels {
        frame[cursor] = 1;
        frame[cursor + 1] = 4;
        frame[cursor + 2] = 0x01;
        cursor += 7;
    }
    frame[cursor] = 0xFE;
    frame[63] = 0x01;
    frame
}

#[test]
fn hardware_si_dma_distinguishes_wr64b_from_joybus_rd64b_and_controller_reads() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(0x200);
    let four_port = pad_read_frame(4);
    rdram.dma_write_bytes(0x40, &four_port);

    // WR64B charges only the 64-byte SI DMA serialization overhead (64 us).
    fabric.write_mmio(SI_DRAM_ADDR_REG, 0x40).unwrap();
    fabric.write_mmio(SI_PIF_ADDR_WR64B_REG, 0).unwrap();
    let write_deadline = fabric.next_deadline().unwrap();
    assert_eq!(write_deadline, at(SI_DMA_BASE_CYCLES.get()));
    fabric
        .advance_to_with_pif(write_deadline, &mut rdram, |_, _, _| {
            unreachable!("WR64B only parses the frame")
        })
        .unwrap();
    fabric.write_mmio(SI_STATUS_REG, 0).unwrap();

    // RD64B executes the 4-port 0x01 Joybus frame: 64 + 100 + 4 * 174 = 860 us.
    fabric.write_mmio(SI_DRAM_ADDR_REG, 0x80).unwrap();
    fabric.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
    let read_deadline = fabric.next_deadline().unwrap();
    let expected_four_port = master_cycles_from_us(64 + 100 + 4 * 174);
    assert_eq!(
        read_deadline.get() - write_deadline.get(),
        expected_four_port
    );
    let mut executed = false;
    fabric
        .advance_to_with_pif(read_deadline, &mut rdram, |_, _, _| executed = true)
        .unwrap();
    assert!(executed);
    fabric.write_mmio(SI_STATUS_REG, 0).unwrap();

    // Controller Manager 1-port read stages and times its own frame atomically:
    // 64 + 100 + 174 = 338 us, strictly shorter than the prior 4-port frame.
    let one_port = pad_read_frame(1);
    let before = fabric.now();
    fabric
        .start_controller_si_dma(
            SiDmaRequest {
                kind: SiDmaKind::ControllerRead,
                dram_addr: RdramAddr::from_offset(0),
            },
            one_port,
        )
        .unwrap();
    let one_port_deadline = fabric.next_deadline().unwrap();
    let expected_one_port = master_cycles_from_us(64 + 100 + 174);
    assert_eq!(one_port_deadline.get() - before.get(), expected_one_port);
    assert!(expected_one_port < expected_four_port);
}

#[test]
fn set_si_latency_override_pins_all_si_dmas_and_is_bound_in_evidence_snapshot() {
    let mut fabric = fabric();
    assert_eq!(fabric.si_latency_override(), None);
    assert_eq!(fabric.evidence_snapshot().si_latency, Cycles::ZERO);

    fabric.set_si_latency(Cycles::new(19));
    assert_eq!(fabric.si_latency_override(), Some(Cycles::new(19)));
    assert_eq!(fabric.evidence_snapshot().si_latency, Cycles::new(19));

    fabric
        .start_controller_si_dma(
            SiDmaRequest {
                kind: SiDmaKind::ControllerRead,
                dram_addr: RdramAddr::from_offset(0),
            },
            pad_read_frame(4),
        )
        .unwrap();
    assert_eq!(fabric.next_deadline(), Some(at(19)));

    let mut rdram = Rdram::new(64);
    fabric
        .advance_to_with_pif(at(19), &mut rdram, |_, _, _| {})
        .unwrap();

    fabric.clear_si_latency_override();
    assert_eq!(fabric.si_latency_override(), None);
    assert_eq!(fabric.evidence_snapshot().si_latency, Cycles::ZERO);

    fabric
        .start_si_dma(SiDmaRequest {
            kind: SiDmaKind::PifToDram,
            dram_addr: RdramAddr::from_offset(0),
        })
        .unwrap();
    assert_eq!(
        fabric.next_deadline(),
        Some(at(19 + master_cycles_from_us(64 + 100 + 4 * 174)))
    );
}

#[test]
fn start_controller_si_dma_leaves_pif_ram_untouched_on_busy_or_overflow() {
    let mut busy = fabric();
    let initial = pad_read_frame(1);
    busy.start_controller_si_dma(
        SiDmaRequest {
            kind: SiDmaKind::ControllerRead,
            dram_addr: RdramAddr::from_offset(0),
        },
        initial,
    )
    .unwrap();
    assert_eq!(
        busy.start_controller_si_dma(
            SiDmaRequest {
                kind: SiDmaKind::ControllerQuery,
                dram_addr: RdramAddr::from_offset(0),
            },
            pad_read_frame(4),
        ),
        Err(DeviceFault::SiBusy)
    );
    assert_eq!(*busy.pif_ram(), initial);

    let mut overflow = fabric();
    assert!(overflow.advance_clock_if_idle(at(u64::MAX - 10)));
    assert_eq!(
        overflow.start_controller_si_dma(
            SiDmaRequest {
                kind: SiDmaKind::ControllerRead,
                dram_addr: RdramAddr::from_offset(0),
            },
            pad_read_frame(4),
        ),
        Err(DeviceFault::DeadlineOverflow)
    );
    assert_eq!(*overflow.pif_ram(), [0u8; 64]);
    assert!(!overflow.evidence_snapshot().joybus_frame_configured);

    let mut seq_overflow = fabric();
    seq_overflow.next_event_sequence = u64::MAX;
    assert_eq!(
        seq_overflow.start_controller_si_dma(
            SiDmaRequest {
                kind: SiDmaKind::ControllerRead,
                dram_addr: RdramAddr::from_offset(0),
            },
            pad_read_frame(4),
        ),
        Err(DeviceFault::DeadlineOverflow)
    );
    assert_eq!(*seq_overflow.pif_ram(), [0u8; 64]);
    assert!(!seq_overflow.evidence_snapshot().joybus_frame_configured);
    assert_eq!(seq_overflow.pending_si_request(), None);
    assert_eq!(seq_overflow.next_deadline(), None);
}

#[test]
fn repeated_rd64b_without_intervening_wr64b_retains_full_joybus_latency() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(0x200);
    let four_port = pad_read_frame(4);
    rdram.dma_write_bytes(0x40, &four_port);

    fabric.write_mmio(SI_DRAM_ADDR_REG, 0x40).unwrap();
    fabric.write_mmio(SI_PIF_ADDR_WR64B_REG, 0).unwrap();
    let write_done = fabric.next_deadline().unwrap();
    fabric
        .advance_to_with_pif(write_done, &mut rdram, |_, _, _| {
            unreachable!("WR64B only parses the frame")
        })
        .unwrap();
    fabric.write_mmio(SI_STATUS_REG, 0).unwrap();

    let expected_read = master_cycles_from_us(64 + 100 + 4 * 174);
    for poll in 0..2 {
        let start = fabric.now();
        fabric.write_mmio(SI_DRAM_ADDR_REG, 0x80).unwrap();
        fabric.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
        let deadline = fabric.next_deadline().unwrap();
        assert_eq!(
            deadline.get() - start.get(),
            expected_read,
            "poll {poll} must charge full 4-port Joybus wire latency"
        );
        fabric
            .advance_to_with_pif(deadline, &mut rdram, |_, _, _| {})
            .unwrap();
        fabric.write_mmio(SI_STATUS_REG, 0).unwrap();
    }
}

#[test]
#[should_panic(expected = "must use start_controller_si_dma")]
fn start_si_dma_rejects_controller_manager_requests() {
    let mut fabric = fabric();
    let _ = fabric.start_si_dma(SiDmaRequest {
        kind: SiDmaKind::ControllerRead,
        dram_addr: RdramAddr::from_offset(0),
    });
}

#[test]
fn si_64us_window_survives_cold_code_and_dcache_latency() {
    use fn64_cpu_runtime::{cpi, take_mmio_stall_cycles, RecompContext};
    let mut fabric = fabric();
    let mut rdram = Rdram::new(0x200);
    rdram.dma_write_bytes(0x40, &pad_read_frame(1));
    fabric.write_mmio(SI_DRAM_ADDR_REG, 0x40).unwrap();
    fabric.write_mmio(SI_PIF_ADDR_WR64B_REG, 0).unwrap();
    assert_eq!(fabric.next_deadline(), Some(at(6_000)));

    // One cold LW per distinct data line before the next request.
    let mut bytes = [0; 2048];
    let mem = fn64_cpu_runtime::Rdram::new(&mut bytes);
    let ctx = RecompContext::new();
    cpi::reset_caches();
    take_mmio_stall_cycles();
    let code = 128 + cpi::block_fetch_cost(0x8000_1000, 0x1000, 128);
    for i in 0..128 {
        mem.try_load_w_translated(&ctx, 0xffff_ffff_8000_0000 + 16 * i).unwrap();
    }
    fabric.advance_to(at(u64::from(code)), &mut rdram).unwrap();
    assert_eq!(fabric.si_status() & 1, 1);
    let elapsed = code + take_mmio_stall_cycles();
    fabric.advance_to(at(u64::from(elapsed)), &mut rdram).unwrap();
    assert_eq!(fabric.si_status() & 1, 0);
    assert!(fabric.interrupt_pending(InterruptSource::Si));
    fabric.write_mmio(SI_STATUS_REG, 0).unwrap();
    fabric.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
    assert_eq!(fabric.si_status() & 9, 1);
}

#[test]
fn dram_to_pif_commits_staged_write_bytes_even_if_source_rdram_is_overwritten_in_flight() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(0x200);
    let four_port = pad_read_frame(4);
    let mut all_skip = [0u8; 64];
    for word in all_skip[..60].chunks_exact_mut(4) {
        word.copy_from_slice(&[0x00, 0x00, 0x00, 0xff]);
    }
    rdram.dma_write_bytes(0x40, &four_port);

    fabric.write_mmio(SI_DRAM_ADDR_REG, 0x40).unwrap();
    fabric.write_mmio(SI_PIF_ADDR_WR64B_REG, 0).unwrap();
    fabric.stage_pending_si_write(four_port);
    assert_eq!(fabric.next_deadline(), Some(at(6_000)));

    // Guest clears the source buffer in RDRAM while WR64B is still in flight
    // and attempts an overlapping RD64B before completion.
    fabric.advance_to(at(100), &mut rdram).unwrap();
    rdram.dma_write_bytes(0x40, &all_skip);
    assert_eq!(fabric.si_status() & 1, 1);
    assert_eq!(
        fabric.write_mmio(SI_PIF_ADDR_RD64B_REG, 0),
        Err(DeviceFault::SiBusy)
    );
    assert_eq!(fabric.si_status() & 9, 9);

    // PIF RAM stays untouched until the exact 6,000-cycle commit boundary.
    fabric.advance_to(at(5_999), &mut rdram).unwrap();
    let mid = fabric.evidence_snapshot();
    assert_eq!(mid.pif_ram, [0u8; 64]);
    assert!(!mid.joybus_frame_configured);

    // At t=6,000, the staged 4-port 0x01 frame commits, not the overwritten all-skip bytes.
    fabric.advance_to(at(6_000), &mut rdram).unwrap();
    let snap = fabric.evidence_snapshot();
    assert_eq!(snap.guest.si_status & 1, 0);
    assert!(snap.joybus_frame_configured);
    let mut expected_pif = four_port;
    expected_pif[63] = 0;
    assert_eq!(snap.pif_ram, expected_pif);

    // Subsequent RD64B charges full 4-port Joybus wire latency and executes the 0x01 frame.
    fabric.write_mmio(SI_STATUS_REG, 0).unwrap();
    fabric.write_mmio(SI_DRAM_ADDR_REG, 0x80).unwrap();
    fabric.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
    let expected_read = master_cycles_from_us(64 + 100 + 4 * 174);
    let read_done = fabric.next_deadline().unwrap();
    assert_eq!(read_done.get() - 6_000, expected_read);
    let mut executed = None;
    fabric
        .advance_to_with_pif(read_done, &mut rdram, |_, pif_ram, _| {
            executed = Some(*pif_ram);
        })
        .unwrap();
    assert_eq!(executed, Some(expected_pif));
}

#[test]
fn pending_si_staged_write_round_trips_through_fabric_save_state() {
    use crate::state_codec::{decode_state, encode_state};

    let mut fabric = fabric();
    let mut rdram = Rdram::new(0x200);
    let four_port = pad_read_frame(4);
    rdram.dma_write_bytes(0x40, &four_port);

    fabric.write_mmio(SI_DRAM_ADDR_REG, 0x40).unwrap();
    fabric.write_mmio(SI_PIF_ADDR_WR64B_REG, 0).unwrap();
    fabric.stage_pending_si_write(four_port);
    let wire = encode_state(&fabric.save_state());
    let decoded = decode_state(&wire).expect("DeviceFabricState roundtrip decode");

    // Overwrite source RDRAM and restore into a fresh fabric before completion.
    rdram.dma_write_bytes(0x40, &[0xA5; 64]);
    let mut restored = super::fabric();
    restored.load_state(decoded);
    assert_eq!(
        restored.evidence_snapshot().pending_si,
        fabric.evidence_snapshot().pending_si
    );
    restored.advance_to(at(6_000), &mut rdram).unwrap();
    let mut expected_pif = four_port;
    expected_pif[63] = 0;
    assert_eq!(restored.evidence_snapshot().pif_ram, expected_pif);
}
