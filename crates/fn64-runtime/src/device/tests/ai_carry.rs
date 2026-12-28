use super::*;

#[test]
fn ai_dma_8kib_boundary_carries_into_next_transfer() {
    let mut fabric = fabric();
    fabric.configure_tv_type(TvType::Ntsc).unwrap();
    fabric.write_mmio(AI_DACRATE_REG, 0x08a4).unwrap();
    fabric.write_mmio(AI_BITRATE_REG, 0x0f).unwrap();
    fabric.write_mmio(AI_CONTROL_REG, 1).unwrap();
    let sample_rate_hz = fabric.ai_sample_rate_hz().unwrap();

    // Transfer 1: 0x003f_4000..0x003f_6000 ends on an exact 8 KiB (0x2000) page boundary.
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x003f_4000).unwrap();
    let first = fabric.write_mmio(AI_LEN_REG, 0x2000).unwrap();
    let first_expected = AiDmaRequest {
        dram_addr: RdramAddr::from_offset(0x003f_4000),
        len: 0x2000,
        sample_rate_hz,
    };
    assert_eq!(
        first,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(1),
            request: first_expected,
            start: Some(AiDmaStart {
                id: AiDmaId(1),
                request: first_expected,
                started_at: crate::EmulatedInstant::ZERO,
                dacrate: 0x08a4,
            }),
        })
    );

    // Transfer 2: guest libultra's hdwrBugFlag subtracts 0x2000 (0x003f_2000),
    // and RCP's delayed 8 KiB carry adds +0x2000 back -> effective 0x003f_4000.
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x003f_2000).unwrap();
    let second = fabric.write_mmio(AI_LEN_REG, 0x2000).unwrap();
    let second_expected = AiDmaRequest {
        dram_addr: RdramAddr::from_offset(0x003f_4000),
        len: 0x2000,
        sample_rate_hz,
    };
    assert_eq!(
        second,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(2),
            request: second_expected,
            start: None,
        })
    );
    assert_eq!(fabric.ai_dram_addr().offset(), 0x003f_2000);

    // Promote transfer 2 when transfer 1 finishes; AiDmaStarted carries effective address.
    let d1 = fabric.current_ai.unwrap().deadline;
    let mut rdram = Rdram::new(0);
    let notes = fabric.advance_to(d1, &mut rdram).unwrap();
    assert_eq!(
        notes,
        vec![
            DeviceNotification::AiDmaStarted(AiDmaStart {
                id: AiDmaId(2),
                request: second_expected,
                started_at: d1,
                dacrate: 0x08a4,
            }),
            DeviceNotification::AiDmaComplete(first_expected),
        ]
    );

    // Transfer 3: still receives carry from transfer 2 (0x3f2000 + 0x2000 -> 0x3f4000),
    // but ends mid-page (0x3f4000 + 0x1000 = 0x3f5000), clearing the carry latch.
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x003f_2000).unwrap();
    let third = fabric.write_mmio(AI_LEN_REG, 0x1000).unwrap();
    assert_eq!(
        third,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(3),
            request: AiDmaRequest {
                dram_addr: RdramAddr::from_offset(0x003f_4000),
                len: 0x1000,
                sample_rate_hz,
            },
            start: None,
        })
    );

    // Drain transfer 2 so slot 1 is free, then transfer 4 must NOT get a carry.
    let d2 = fabric.current_ai.unwrap().deadline;
    fabric.advance_to(d2, &mut rdram).unwrap();
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x003f_2000).unwrap();
    let fourth = fabric.write_mmio(AI_LEN_REG, 0x80).unwrap();
    assert_eq!(
        fourth,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(4),
            request: AiDmaRequest {
                dram_addr: RdramAddr::from_offset(0x003f_2000),
                len: 0x80,
                sample_rate_hz,
            },
            start: None,
        })
    );
}

#[test]
fn ai_dma_carry_persists_across_zero_len_and_wraps_24bit() {
    let mut fabric = fabric();
    fabric.configure_tv_type(TvType::Ntsc).unwrap();
    fabric.write_mmio(AI_DACRATE_REG, 1_520).unwrap();
    fabric.write_mmio(AI_CONTROL_REG, 1).unwrap();
    let sample_rate_hz = fabric.ai_sample_rate_hz().unwrap();

    // Transfer 1 ends on an 8 KiB boundary -> sets carry latch.
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_1000).unwrap();
    fabric.write_mmio(AI_LEN_REG, 0x1000).unwrap();

    // A masked-zero AI_LEN slot does not execute the hardware sample read loop,
    // so it must not consume or clear the delayed carry latch.
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_0000).unwrap();
    assert_eq!(
        fabric.write_mmio(AI_LEN_REG, 0).unwrap(),
        DeviceMmioWriteEffect::None
    );

    // Drain transfer 1 and the zero-length slot.
    let mut rdram = Rdram::new(0);
    let d1 = fabric.current_ai.unwrap().deadline;
    fabric.advance_to(d1, &mut rdram).unwrap();
    let d_zero = fabric.current_ai.unwrap().deadline;
    fabric.advance_to(d_zero, &mut rdram).unwrap();

    // Next nonzero transfer at 0x00ff_e000 receives the delayed +0x2000 carry,
    // wrapping cleanly within the 24-bit AI address domain to 0x0000_0000.
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x00ff_e000).unwrap();
    let wrapped = fabric.write_mmio(AI_LEN_REG, 0x1000).unwrap();
    let expected = AiDmaRequest {
        dram_addr: RdramAddr::from_offset(0x0000_0000),
        len: 0x1000,
        sample_rate_hz,
    };
    assert_eq!(
        wrapped,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(3),
            request: expected,
            start: Some(AiDmaStart {
                id: AiDmaId(3),
                request: expected,
                started_at: d_zero,
                dacrate: 1_520,
            }),
        })
    );
}

#[test]
fn ai_dma_carry_full_fifo_rejection_does_not_mutate_latch() {
    let mut fabric = fabric();
    fabric.configure_tv_type(TvType::Ntsc).unwrap();
    fabric.write_mmio(AI_DACRATE_REG, 1_520).unwrap();
    fabric.write_mmio(AI_CONTROL_REG, 1).unwrap();
    let sample_rate_hz = fabric.ai_sample_rate_hz().unwrap();

    // Fill slot 0 (non-boundary) and slot 1 (ends on 0x2000 boundary -> carry=true).
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_1000).unwrap();
    fabric.write_mmio(AI_LEN_REG, 0x80).unwrap();
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_1000).unwrap();
    fabric.write_mmio(AI_LEN_REG, 0x1000).unwrap();

    // Rejected 3rd submit (non-boundary) must not clear the carry latch.
    let err = fabric.start_ai_dma(AiDmaRequest {
        dram_addr: RdramAddr::from_offset(0x0000_4000),
        len: 0x80,
        sample_rate_hz,
    });
    assert_eq!(err, Err(DeviceFault::AiFull));

    let mut rdram = Rdram::new(0);
    let d1 = fabric.current_ai.unwrap().deadline;
    fabric.advance_to(d1, &mut rdram).unwrap();

    // Slot 1 is now free; the next accepted DMA must still receive +0x2000 carry.
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_4000).unwrap();
    let after = fabric.write_mmio(AI_LEN_REG, 0x80).unwrap();
    assert_eq!(
        after,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(3),
            request: AiDmaRequest {
                dram_addr: RdramAddr::from_offset(0x0000_6000),
                len: 0x80,
                sample_rate_hz,
            },
            start: None,
        })
    );
}

#[test]
fn raw_mmio_full_fifo_ignores_dram_addr_and_nonzero_len_without_mutating_carry() {
    let mut fabric = fabric();
    fabric.configure_tv_type(TvType::Ntsc).unwrap();
    fabric.write_mmio(AI_DACRATE_REG, 1_520).unwrap();
    fabric.write_mmio(AI_CONTROL_REG, 1).unwrap();
    let sample_rate_hz = fabric.ai_sample_rate_hz().unwrap();

    // Fill slot 0 (non-boundary) and slot 1 (ends on 0x2000 boundary -> carry=true).
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_1000).unwrap();
    fabric.write_mmio(AI_LEN_REG, 0x80).unwrap();
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_1000).unwrap();
    fabric.write_mmio(AI_LEN_REG, 0x1000).unwrap();
    assert!(fabric.ai_dma_address_carry());
    let full_before = fabric.evidence_snapshot();

    // While FULL, raw MMIO writes to AI_DRAM_ADDR and nonzero AI_LEN are ignored
    // (matching ares/n64/ai/io.cpp): no error, raw address preserved, carry unchanged.
    assert_eq!(
        fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_4000).unwrap(),
        DeviceMmioWriteEffect::None
    );
    assert_eq!(fabric.ai_dram_addr().offset(), 0x0000_1000);
    assert_eq!(
        fabric.write_mmio(AI_LEN_REG, 0x80).unwrap(),
        DeviceMmioWriteEffect::None
    );
    assert!(fabric.ai_dma_address_carry());
    assert_eq!(fabric.evidence_snapshot(), full_before);

    // Typed start_ai_dma still reports DeviceFault::AiFull.
    assert_eq!(
        fabric.start_ai_dma(AiDmaRequest {
            dram_addr: RdramAddr::from_offset(0x0000_4000),
            len: 0x80,
            sample_rate_hz,
        }),
        Err(DeviceFault::AiFull)
    );

    // Drain slot 0; a subsequent raw MMIO enqueue succeeds and observes the preserved carry.
    let mut rdram = Rdram::new(0);
    let d1 = fabric.current_ai.unwrap().deadline;
    fabric.advance_to(d1, &mut rdram).unwrap();
    assert_eq!(fabric.ai_dram_addr().offset(), 0x0000_1000);

    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_4000).unwrap();
    assert_eq!(fabric.ai_dram_addr().offset(), 0x0000_4000);
    let after = fabric.write_mmio(AI_LEN_REG, 0x80).unwrap();
    assert_eq!(
        after,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(3),
            request: AiDmaRequest {
                dram_addr: RdramAddr::from_offset(0x0000_6000),
                len: 0x80,
                sample_rate_hz,
            },
            start: None,
        })
    );
    assert!(!fabric.ai_dma_address_carry());
}

#[test]
fn raw_mmio_full_fifo_zero_len_ignores_without_clock_fault_or_state_mutation() {
    let mut fabric = fabric();
    fabric.configure_tv_type(TvType::Ntsc).unwrap();
    fabric.write_mmio(AI_DACRATE_REG, 1_520).unwrap();
    fabric.write_mmio(AI_CONTROL_REG, 1).unwrap();

    // Fill slot 0 (non-boundary) and slot 1 (ends on 0x2000 boundary -> carry=true).
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_1000).unwrap();
    fabric.write_mmio(AI_LEN_REG, 0x80).unwrap();
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x0000_1000).unwrap();
    fabric.write_mmio(AI_LEN_REG, 0x1000).unwrap();
    assert!(fabric.ai_dma_address_carry());
    let current_before = fabric.current_ai;
    let queued_before = fabric.queued_ai;
    let status_before = fabric.read_mmio(AI_STATUS_REG).unwrap();
    let dram_before = fabric.ai_dram_addr().offset();
    let next_id_before = fabric.next_ai_dma_id;

    // Clear the typed TV standard so `ai_sample_rate_hz()` would fail with
    // `AiClockUnconfigured` if the full-FIFO check did not run first.
    fabric.arm_vi(Cycles::new(10)).unwrap();
    assert_eq!(
        fabric.ai_sample_rate_hz(),
        Err(DeviceFault::AiClockUnconfigured)
    );

    assert_eq!(
        fabric.write_mmio(AI_LEN_REG, 0).unwrap(),
        DeviceMmioWriteEffect::None
    );
    assert_eq!(
        fabric.write_mmio(AI_LEN_REG, 0x7).unwrap(),
        DeviceMmioWriteEffect::None
    );
    assert!(fabric.ai_dma_address_carry());
    assert_eq!(fabric.current_ai, current_before);
    assert_eq!(fabric.queued_ai, queued_before);
    assert_eq!(fabric.read_mmio(AI_STATUS_REG).unwrap(), status_before);
    assert_eq!(fabric.ai_dram_addr().offset(), dram_before);
    assert_eq!(fabric.next_ai_dma_id, next_id_before);
}

#[test]
fn raw_ai_dma_wraps_across_24bit_domain_and_preserves_carry_rules() {
    let mut fabric = fabric();
    fabric.configure_tv_type(TvType::Ntsc).unwrap();
    fabric.write_mmio(AI_DACRATE_REG, 1_520).unwrap();
    fabric.write_mmio(AI_BITRATE_REG, 0x0f).unwrap();
    fabric.write_mmio(AI_CONTROL_REG, 1).unwrap();
    let sample_rate_hz = fabric.ai_sample_rate_hz().unwrap();

    // Exact minimal counterexample: AI_DRAM_ADDR = 0x00FF_FFFF (aligned to
    // 0x00FF_FFF8) + AI_LEN = 16 wraps modulo 2^24 to 0x0000_0008.
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x00ff_ffff).unwrap();
    assert_eq!(fabric.ai_dram_addr().offset(), 0x00ff_fff8);
    let wrapped = fabric.write_mmio(AI_LEN_REG, 16).unwrap();
    let expected_first = AiDmaRequest {
        dram_addr: RdramAddr::from_offset(0x00ff_fff8),
        len: 16,
        sample_rate_hz,
    };
    assert_eq!(
        wrapped,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(1),
            request: expected_first,
            start: Some(AiDmaStart {
                id: AiDmaId(1),
                request: expected_first,
                started_at: crate::EmulatedInstant::ZERO,
                dacrate: 1_520,
            }),
        })
    );
    assert!(!fabric.ai_dma_address_carry());

    // Multi-word wrap ending on an exact 8 KiB page boundary (0x00FF_FFF8 +
    // 0x2008 = 0x0100_2000 -> 0x0000_2000 mod 2^24) arms the delayed carry.
    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x00ff_ffff).unwrap();
    let boundary_wrap = fabric.write_mmio(AI_LEN_REG, 0x200f).unwrap();
    let expected_second = AiDmaRequest {
        dram_addr: RdramAddr::from_offset(0x00ff_fff8),
        len: 0x2008,
        sample_rate_hz,
    };
    assert_eq!(
        boundary_wrap,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(2),
            request: expected_second,
            start: None,
        })
    );
    assert!(fabric.ai_dma_address_carry());

    // Drain slot 0, then verify delayed +0x2000 carry landing on 0x00FF_FFF8
    // also wraps cleanly across 0x0100_0000 without faulting.
    let mut rdram = Rdram::new(0);
    let d1 = fabric.current_ai.unwrap().deadline;
    let notes = fabric.advance_to(d1, &mut rdram).unwrap();
    assert_eq!(
        notes,
        vec![
            DeviceNotification::AiDmaStarted(AiDmaStart {
                id: AiDmaId(2),
                request: expected_second,
                started_at: d1,
                dacrate: 1_520,
            }),
            DeviceNotification::AiDmaComplete(expected_first),
        ]
    );
    assert!(fabric.interrupt_pending(InterruptSource::Ai));

    fabric.write_mmio(AI_DRAM_ADDR_REG, 0x00ff_dff8).unwrap();
    let carried_wrap = fabric.write_mmio(AI_LEN_REG, 16).unwrap();
    assert_eq!(
        carried_wrap,
        DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
            id: AiDmaId(3),
            request: AiDmaRequest {
                dram_addr: RdramAddr::from_offset(0x00ff_fff8),
                len: 16,
                sample_rate_hz,
            },
            start: None,
        })
    );
    assert!(!fabric.ai_dma_address_carry());

    // Typed start_ai_dma continues to reject 24-bit range overflow.
    let d2 = fabric.current_ai.unwrap().deadline;
    fabric.advance_to(d2, &mut rdram).unwrap();
    assert_eq!(
        fabric.start_ai_dma(AiDmaRequest {
            dram_addr: RdramAddr::from_offset(0x00ff_fff8),
            len: 16,
            sample_rate_hz,
        }),
        Err(DeviceFault::AiDmaRangeOverflow {
            address: 0x00ff_fff8,
            len: 16,
        })
    );
}
