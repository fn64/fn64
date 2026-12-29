use super::*;

    #[test]
    fn rcp_pi_timing_uses_programmed_domain_and_transfer_geometry() {
        let model = RcpPiTiming;
        let timing = PiDomainTiming {
            latency: 0x40,
            pulse_width: 0x12,
            page_size: 7,
            release: 3,
        };
        let request = |offset, len| PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0),
            device: PiDeviceAddress::RomOffset(offset),
            len,
        };

        // Independent constants cover the special complete 128-byte buffer,
        // one complete 512-byte page, and a 512-byte transfer split evenly
        // across two pages.
        assert_eq!(
            model.completion_latency(request(0, 128), timing),
            Cycles::new(2_369)
        );
        assert_eq!(
            model.completion_latency(request(0, 512), timing),
            Cycles::new(9_719)
        );
        assert_eq!(
            model.completion_latency(request(256, 512), timing),
            Cycles::new(9_837)
        );
        assert_eq!(
            model.evidence_bytes(),
            b"fn64.pi-timing.rcp-domain.v1\0"
        );
    }

    #[test]
    fn rcp_pi_timing_rounds_odd_raw_lengths_to_a_halfword() {
        let model = RcpPiTiming;
        let timing = PiDomainTiming::default();
        let request = |len| PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0),
            device: PiDeviceAddress::RomOffset(0),
            len,
        };

        assert_eq!(
            model.completion_latency(request(1), timing),
            model.completion_latency(request(2), timing)
        );
    }

    #[test]
    fn rcp_pi_timing_keeps_typed_and_raw_dma_busy_until_the_exact_deadline() {
        let rom = (0u8..=127).collect::<Vec<_>>();
        let make_fabric = || {
            let mut fabric = DeviceFabric::new(
                PiDma::new(InMemoryRom::new(rom.clone())),
                RcpPiTiming,
            );
            fabric.set_pi_domain_timing(
                PiDomain::Domain1,
                PiDomainTiming {
                    latency: 0x40,
                    pulse_width: 0x12,
                    page_size: 7,
                    release: 3,
                },
            );
            fabric
        };
        let request = PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0),
            device: PiDeviceAddress::RomOffset(0),
            len: 128,
        };
        let mut typed = make_fabric();
        let mut raw = make_fabric();
        let mut typed_rdram = Rdram::new(128);
        let mut raw_rdram = Rdram::new(128);

        typed.start_pi_dma(request).unwrap();
        raw.write_mmio(PI_DRAM_ADDR_REG, 0).unwrap();
        raw.write_mmio(PI_CART_ADDR_REG, 0x1000_0000).unwrap();
        raw.write_mmio(PI_WR_LEN_REG, 127).unwrap();
        assert_eq!(raw.snapshot(), typed.snapshot());

        for (fabric, rdram) in [
            (&mut typed, &mut typed_rdram),
            (&mut raw, &mut raw_rdram),
        ] {
            assert!(fabric
                .advance_to(at(2_368), rdram)
                .unwrap()
                .is_empty());
            assert_ne!(
                fabric.read_mmio(PI_STATUS_REG).unwrap() & PI_STATUS_DMA_BUSY,
                0
            );
            assert_eq!(rdram.read_bytes(0, 128), vec![0; 128]);
            assert_eq!(
                fabric.advance_to(at(2_369), rdram).unwrap(),
                vec![DeviceNotification::PiDmaComplete(DmaCompletion {
                    direction: request.direction,
                    dram_addr: request.dram_addr,
                    device: request.device,
                    len: request.len,
                })]
            );
            assert_eq!(
                fabric.read_mmio(PI_STATUS_REG).unwrap() & PI_STATUS_DMA_BUSY,
                0
            );
            assert_ne!(rdram.read_bytes(0, 128), vec![0; 128]);
        }
        assert_eq!(raw.snapshot(), typed.snapshot());
        assert_eq!(raw.trace(), typed.trace());
        assert_eq!(
            raw_rdram.read_bytes(0, 128),
            typed_rdram.read_bytes(0, 128)
        );
    }

    #[test]
    fn release_evidence_distinguishes_pif_state_that_the_compact_snapshot_cannot() {
        let mut left = fabric();
        let mut right = fabric();
        left.pif_ram_cpu_write_w(0, 0x1122_3344).unwrap();
        right.pif_ram_cpu_write_w(0, 0x5566_7788).unwrap();

        assert_eq!(left.snapshot(), right.snapshot());
        assert_ne!(left.evidence_snapshot(), right.evidence_snapshot());

        let request = SiDmaRequest {
            kind: SiDmaKind::PifToDram,
            dram_addr: RdramAddr::from_offset(0),
        };
        for device in [&mut left, &mut right] {
            device.advance_to(device.next_deadline().unwrap(), &mut Rdram::new(0)).unwrap();
            device.write_mmio(SI_STATUS_REG, 0).unwrap();
        }
        left.start_si_dma(request).unwrap();
        right.start_si_dma(request).unwrap();
        let left_deadline = left.next_deadline().unwrap();
        let right_deadline = right.next_deadline().unwrap();
        let mut left_rdram = Rdram::new(64);
        let mut right_rdram = Rdram::new(64);
        left.advance_to_with_pif(left_deadline, &mut left_rdram, |_, _, _| {})
            .unwrap();
        right
            .advance_to_with_pif(right_deadline, &mut right_rdram, |_, _, _| {})
            .unwrap();
        assert_ne!(left_rdram.read_bytes(0, 64), right_rdram.read_bytes(0, 64));
    }


    #[test]
    fn release_evidence_binds_rsp_memory_and_queued_ai_identity() {
        let mut left = fabric();
        let mut right = fabric();
        left.write_mmio(MmioAddr::new(SP_DMEM_START), 0x1122_3344)
            .unwrap();
        right
            .write_mmio(MmioAddr::new(SP_DMEM_START), 0x5566_7788)
            .unwrap();
        assert_eq!(left.snapshot(), right.snapshot());
        assert_ne!(left.evidence_snapshot(), right.evidence_snapshot());

        let current = AiDmaRequest {
            dram_addr: RdramAddr::from_offset(0x20),
            len: 0x100,
            sample_rate_hz: TvType::Ntsc.vi_clock_hz(),
        };
        let mut left = fabric();
        let mut right = fabric();
        left.configure_tv_type(TvType::Ntsc).unwrap();
        right.configure_tv_type(TvType::Ntsc).unwrap();
        left.write_mmio(AI_CONTROL_REG, 1).unwrap();
        right.write_mmio(AI_CONTROL_REG, 1).unwrap();
        left.start_ai_dma(current).unwrap();
        right.start_ai_dma(current).unwrap();
        left.start_ai_dma(AiDmaRequest {
            dram_addr: RdramAddr::from_offset(0x200),
            ..current
        })
        .unwrap();
        right
            .start_ai_dma(AiDmaRequest {
                dram_addr: RdramAddr::from_offset(0x200),
                len: 0x108,
                ..current
            })
            .unwrap();
        assert_eq!(left.snapshot(), right.snapshot());
        assert_ne!(left.evidence_snapshot(), right.evidence_snapshot());
    }


    #[test]
    fn release_evidence_binds_save_bytes_and_pending_eeprom_programming() {
        use crate::save::{InMemorySaveStorage, SaveType};

        let mut left = fabric();
        let mut right = fabric();
        left.pi_dma_mut()
            .set_save(Box::new(InMemorySaveStorage::for_device(
                SaveType::Eeprom4k,
            )));
        right
            .pi_dma_mut()
            .set_save(Box::new(InMemorySaveStorage::for_device(
                SaveType::Eeprom4k,
            )));
        left.pi_dma_mut().save_write_from(0, &[0x11; 8]);
        right.pi_dma_mut().save_write_from(0, &[0x22; 8]);
        assert_eq!(left.snapshot(), right.snapshot());
        assert_ne!(left.evidence_snapshot(), right.evidence_snapshot());

        left.pi_dma_mut().save_write_from(0, &[0x33; 8]);
        right.pi_dma_mut().save_write_from(0, &[0x33; 8]);
        left.pi_dma_mut()
            .start_eeprom_write(Cycles::ZERO, 1, [0x44; 8])
            .unwrap();
        right
            .pi_dma_mut()
            .start_eeprom_write(Cycles::ZERO, 1, [0x55; 8])
            .unwrap();
        assert_eq!(left.snapshot(), right.snapshot());
        assert_ne!(left.evidence_snapshot(), right.evidence_snapshot());
    }


    #[test]
    #[should_panic(expected = "PiTimingModel::evidence_bytes must identify")]
    fn release_evidence_rejects_an_unidentified_pi_timing_policy() {
        struct UnidentifiedTiming;
        impl PiTimingModel for UnidentifiedTiming {
            fn completion_latency(
                &self,
                _request: PiDmaRequest,
                _timing: PiDomainTiming,
            ) -> Cycles {
                Cycles::new(1)
            }

            fn evidence_bytes(&self) -> Vec<u8> {
                Vec::new()
            }
        }

        let mut fabric =
            DeviceFabric::new(PiDma::new(InMemoryRom::new(Vec::new())), UnidentifiedTiming);
        let _ = fabric.evidence_snapshot();
    }


    #[test]
    fn raw_mi_mask_commands_drive_the_cpu_interrupt_gate() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        let request = PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0x20),
            device: PiDeviceAddress::RomOffset(0x10),
            len: 4,
        };
        fabric.start_pi_dma(request).unwrap();
        fabric.advance_to(at(12), &mut rdram).unwrap();

        assert!(!fabric.cpu_interrupt_pending());
        fabric.write_mmio(MI_INTR_MASK_REG, 1 << 9).unwrap();
        assert_eq!(
            fabric.read_mmio(MI_INTR_MASK_REG).unwrap(),
            InterruptSource::Pi.bit()
        );
        assert!(fabric.cpu_interrupt_pending());

        fabric.write_mmio(MI_INTR_MASK_REG, 1 << 8).unwrap();
        assert_eq!(fabric.read_mmio(MI_INTR_MASK_REG).unwrap(), 0);
        assert!(!fabric.cpu_interrupt_pending());
    }

    #[test]
    fn host_interrupt_service_requires_an_enabled_level_and_consumes_its_token() {
        let mut fabric = fabric();
        fabric.raise_interrupt(InterruptSource::Si);
        assert!(
            fabric
                .prepare_host_interrupt_service(InterruptSource::Si)
                .is_none(),
            "a masked raw-polled source must not be acknowledged by HostKernel"
        );

        fabric.set_interrupt_mask(InterruptSource::Si, true);
        let prepared = fabric
            .prepare_host_interrupt_service(InterruptSource::Si)
            .expect("enabled pending SI source did not prepare");
        let serviced = fabric.commit_host_interrupt_service(prepared);
        assert_eq!(serviced.source(), InterruptSource::Si);
        assert!(!fabric.interrupt_pending(InterruptSource::Si));
        assert!(
            fabric
                .prepare_host_interrupt_service(InterruptSource::Si)
                .is_none(),
            "acknowledged source prepared a second service"
        );
    }

#[test]
#[should_panic(expected = "HostKernel interrupt service occurrence became stale")]
fn exact_host_interrupt_service_cannot_clear_a_later_same_source_occurrence() {
    let mut fabric = fabric();
    fabric.set_interrupt_mask(InterruptSource::Si, true);
    let first = InterruptOccurrence {
        source: InterruptSource::Si,
        at: at(0),
        event_sequence: 7,
    };
    fabric.raise_interrupt_occurrence(first);
    let prepared = fabric
        .prepare_host_interrupt_occurrence_service(first)
        .expect("exact first occurrence did not prepare");

    fabric.clear_interrupt(InterruptSource::Si);
    fabric.raise_interrupt_occurrence(InterruptOccurrence {
        event_sequence: 8,
        ..first
    });
    fabric.commit_host_interrupt_service(prepared);
}

#[test]
#[should_panic(expected = "arrived while its MI level remained pending")]
fn repeated_exact_occurrence_never_source_deduplicates_silently() {
    let mut fabric = fabric();
    let first = InterruptOccurrence {
        source: InterruptSource::Si,
        at: at(0),
        event_sequence: 7,
    };
    fabric.raise_interrupt_occurrence(first);
    fabric.raise_interrupt_occurrence(InterruptOccurrence {
        event_sequence: 8,
        ..first
    });
}

    #[test]
    fn every_rcp_source_uses_the_same_level_sensitive_mi_gate() {
        let mut fabric = fabric();
        for source in [
            InterruptSource::Sp,
            InterruptSource::Si,
            InterruptSource::Ai,
            InterruptSource::Vi,
            InterruptSource::Pi,
            InterruptSource::Dp,
        ] {
            fabric.set_interrupt_mask(source, true);
            fabric.raise_interrupt(source);
            fabric.raise_interrupt(source);
            assert!(fabric.interrupt_pending(source));
            assert!(fabric.cpu_interrupt_pending());
            fabric.clear_interrupt(source);
            assert!(!fabric.interrupt_pending(source));
            fabric.set_interrupt_mask(source, false);
        }
        assert_eq!(
            fabric
                .trace()
                .iter()
                .filter(|event| matches!(event.kind, DeviceTraceKind::MiInterruptRaised(_)))
                .count(),
            6
        );
        assert_eq!(
            fabric
                .trace()
                .iter()
                .filter(|event| matches!(event.kind, DeviceTraceKind::MiInterruptCleared(_)))
                .count(),
            6
        );
    }


    #[test]
    fn ai_fifo_drains_on_guest_cycles_and_raises_one_shared_mi_source() {
        let mut fabric = fabric();
        fabric.configure_tv_type(TvType::Ntsc).unwrap();
        fabric.write_mmio(AI_CONTROL_REG, 1).unwrap();
        let first = AiDmaRequest {
            dram_addr: RdramAddr::from_offset(0x1000),
            len: 400,
            sample_rate_hz: TvType::Ntsc.vi_clock_hz(),
        };
        let second = AiDmaRequest {
            dram_addr: RdramAddr::from_offset(0x2000),
            ..first
        };
        fabric.start_ai_dma(first).unwrap();
        fabric.start_ai_dma(second).unwrap();
        assert_eq!(
            fabric.ai_status(),
            AI_STATUS_ENABLED | AI_STATUS_BUSY | AI_STATUS_FULL | 1
        );
        assert_eq!(fabric.ai_length(), 400);
        assert_eq!(fabric.start_ai_dma(first), Err(DeviceFault::AiFull));

        let mut rdram = Rdram::new(0x100);
        assert!(fabric
            .advance_to(at(192), &mut rdram)
            .unwrap()
            .is_empty());
        assert!(fabric.ai_length() > 0);
        let first_done = fabric.advance_to(at(193), &mut rdram).unwrap();
        assert_eq!(
            first_done,
            vec![
                DeviceNotification::AiDmaStarted(AiDmaStart {
                    id: AiDmaId(2),
                    request: second,
                    started_at: at(193),
                    dacrate: 0,
                }),
                DeviceNotification::AiDmaComplete(first),
            ]
        );
        assert_eq!(fabric.ai_status(), AI_STATUS_ENABLED | AI_STATUS_BUSY);
        assert_eq!(fabric.ai_length(), 400);
        assert!(fabric.interrupt_pending(InterruptSource::Ai));

        fabric.clear_interrupt(InterruptSource::Ai);
        // The SECOND (final) completion raises AI too. This previously
        // asserted no notification and no interrupt, which made the two
        // completions asymmetric: the first raised because a buffer was
        // queued behind it, the last did not. Hardware does not distinguish
        // them: rcp.h documents `AI_STATUS_FIFO_FULL` as a read status bit
        // (`ultra64/rcp.h:576`) and says only that a WRITE to
        // `AI_STATUS_REG` clears the audio interrupt (`:570`). Nothing makes
        // a FIFO-full transition the raising edge, and the libultra
        // single-buffer contract requires the final completion to signal.
        let second_done = fabric.advance_to(at(386), &mut rdram).unwrap();
        assert_eq!(second_done, vec![DeviceNotification::AiDmaComplete(second)]);
        assert_eq!(fabric.ai_status(), AI_STATUS_ENABLED);
        assert_eq!(fabric.ai_length(), 0);
        assert!(fabric.interrupt_pending(InterruptSource::Ai));
    }


    #[test]
    fn ai_control_gates_drain_without_rejecting_fifo_writes() {
        let mut fabric = fabric();
        fabric.configure_tv_type(TvType::Ntsc).unwrap();
        let request = AiDmaRequest {
            dram_addr: RdramAddr::from_offset(0x1000),
            len: 0x80,
            sample_rate_hz: TvType::Ntsc.vi_clock_hz(),
        };

        fabric.write_mmio(AI_DRAM_ADDR_REG, 0x1000).unwrap();
        let ai_events_before = fabric
            .evidence_snapshot()
            .scheduled_events
            .iter()
            .filter(|event| event.kind == ScheduledDeviceEventKind::Ai)
            .count();
        assert_eq!(
            fabric.write_mmio(AI_LEN_REG, 0x80).unwrap(),
            DeviceMmioWriteEffect::AiDmaAccepted(AiDmaAdmission {
                id: AiDmaId(1),
                request,
                start: None,
            })
        );
        assert_eq!(fabric.ai_status(), AI_STATUS_BUSY);
        assert_eq!(fabric.ai_length(), 0x80);
        assert_eq!(
            fabric
                .evidence_snapshot()
                .scheduled_events
                .iter()
                .filter(|event| event.kind == ScheduledDeviceEventKind::Ai)
                .count(),
            ai_events_before
        );
        fabric.write_mmio(AI_CONTROL_REG, 1).unwrap();
        assert_eq!(fabric.ai_status(), AI_STATUS_ENABLED | AI_STATUS_BUSY);
        assert_eq!(
            fabric
                .evidence_snapshot()
                .scheduled_events
                .iter()
                .filter(|event| event.kind == ScheduledDeviceEventKind::Ai)
                .count(),
            ai_events_before + 1
        );
        fabric.write_mmio(AI_CONTROL_REG, 0).unwrap();
        assert_eq!(fabric.ai_control(), 0);
        assert_eq!(fabric.ai_status(), AI_STATUS_BUSY);
    }


    #[test]
    fn ai_disabled_fifo_accepts_two_slots_and_each_completion_interrupts() {
        let mut fabric = fabric();
        fabric.configure_tv_type(TvType::Ntsc).unwrap();
        let first = AiDmaRequest {
            dram_addr: RdramAddr::from_offset(0x1000),
            len: 8,
            sample_rate_hz: TvType::Ntsc.vi_clock_hz(),
        };
        let second = AiDmaRequest {
            dram_addr: RdramAddr::from_offset(0x2000),
            ..first
        };
        fabric.start_ai_dma(first).unwrap();
        fabric.start_ai_dma(second).unwrap();
        assert_eq!(fabric.ai_status(), AI_STATUS_BUSY | AI_STATUS_FULL | 1);
        assert_eq!(fabric.ai_length(), 8);
        assert_eq!(fabric.start_ai_dma(first), Err(DeviceFault::AiFull));
        assert_eq!(
            fabric
                .evidence_snapshot()
                .scheduled_events
                .iter()
                .filter(|event| event.kind == ScheduledDeviceEventKind::Ai)
                .count(),
            0
        );

        fabric.write_mmio(AI_CONTROL_REG, 1).unwrap();
        let first_deadline = fabric.current_ai.unwrap().deadline;
        let mut rdram = Rdram::new(0);
        assert_eq!(
            fabric.advance_to(first_deadline, &mut rdram).unwrap(),
            vec![
                DeviceNotification::AiDmaStarted(AiDmaStart {
                    id: AiDmaId(2),
                    request: second,
                    started_at: first_deadline,
                    dacrate: 0,
                }),
                DeviceNotification::AiDmaComplete(first),
            ]
        );
        assert!(fabric.interrupt_pending(InterruptSource::Ai));
        assert_eq!(fabric.current_ai.unwrap().request, second);
        assert_eq!(fabric.ai_status(), AI_STATUS_ENABLED | AI_STATUS_BUSY);

        fabric.clear_interrupt(InterruptSource::Ai);
        let second_deadline = fabric.current_ai.unwrap().deadline;
        // The final buffer's completion raises AI as well -- see the note on
        // `ai_fifo_drains_on_guest_cycles_and_raises_one_shared_mi_source`.
        // The test name's "interrupts once" described fn64's FIFO-full gate,
        // not any documented rule.
        assert_eq!(
            fabric.advance_to(second_deadline, &mut rdram).unwrap(),
            vec![DeviceNotification::AiDmaComplete(second)]
        );
        assert_eq!(fabric.ai_status(), AI_STATUS_ENABLED);
        assert!(fabric.interrupt_pending(InterruptSource::Ai));
    }


    #[test]
    fn device_clock_commits_eeprom_without_requiring_another_si_command() {
        use crate::save::{InMemorySaveStorage, SaveType, EEPROM_WRITE_CYCLES};

        let mut fabric = fabric();
        fabric
            .pi_dma_mut()
            .set_save(Box::new(InMemorySaveStorage::for_device(
                SaveType::Eeprom4k,
            )));
        let data = [0x3C; crate::save::EEPROM_BLOCK_SIZE];
        let deadline = fabric
            .pi_dma_mut()
            .start_eeprom_write(Cycles::ZERO, 5, data)
            .unwrap();
        assert_eq!(deadline, EEPROM_WRITE_CYCLES);

        let mut rdram = Rdram::new(0);
        fabric
            .advance_to(at(deadline.get() - 1), &mut rdram)
            .unwrap();
        assert!(
            fabric
                .pi_dma_mut()
                .eeprom_status(Cycles::new(deadline.get() - 1))
                .unwrap()
                .busy
        );
        fabric.advance_to(at(deadline.get()), &mut rdram).unwrap();
        assert_eq!(
            fabric.pi_dma_mut().eeprom_read_block(deadline, 5).unwrap(),
            data
        );
    }


    #[test]
    fn si_write_parses_and_every_read_executes_the_stored_joybus_frame() {
        let mut fabric = fabric();
        fabric.set_si_latency(Cycles::new(5));
        let mut rdram = Rdram::new(0x200);
        let mut frame = [0u8; 64];
        frame[..4].copy_from_slice(&[1, 3, 0xFF, 0]);
        frame[63] = 0x01;
        rdram.dma_write_bytes(0x40, &frame);

        fabric.write_mmio(SI_DRAM_ADDR_REG, 0x40).unwrap();
        fabric.write_mmio(SI_PIF_ADDR_WR64B_REG, 0).unwrap();
        assert_eq!(fabric.si_status() & 1, 1);
        let write_done = fabric
            .advance_to_with_pif(at(5), &mut rdram, |_, _, _| {
                unreachable!("a DRAM-to-PIF write only parses the frame")
            })
            .unwrap();
        assert_eq!(
            write_done,
            vec![DeviceNotification::SiDmaComplete(SiDmaRequest {
                kind: SiDmaKind::DramToPif,
                dram_addr: RdramAddr::from_offset(0x40),
            })]
        );
        assert_eq!(fabric.pif_ram()[63], 0, "parsing clears command bit 0x01");
        assert_eq!(fabric.si_status(), 1 << 12);
        fabric.write_mmio(SI_STATUS_REG, 0).unwrap();

        // libultra polls with reads alone; each one runs the stored frame.
        for (poll, (until, buttons)) in [(10, 0x05), (15, 0x07)].into_iter().enumerate() {
            fabric.write_mmio(SI_DRAM_ADDR_REG, 0x80).unwrap();
            fabric.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
            fabric
                .advance_to_with_pif(at(until), &mut rdram, |_, pif, _| {
                    assert_eq!(&pif[..3], &[1, 3, 0xFF], "poll {poll} sees the frame");
                    pif[3..6].copy_from_slice(&[buttons, 0, 0]);
                })
                .unwrap();
            assert_eq!(rdram.dma_read_bytes_flat(0x83, 3), vec![buttons, 0, 0]);
            assert!(fabric.interrupt_pending(InterruptSource::Si));
            fabric.write_mmio(SI_STATUS_REG, 0).unwrap();
        }
    }

    #[test]
    fn direct_pif_terminate_boot_uses_the_si_owner_and_exact_event_deadline() {
        let mut fabric = fabric();
        fabric.set_pif_control_latency(Cycles::new(5));
        let mut rdram = Rdram::new(0);

        assert_eq!(fabric.next_deadline(), None);
        assert!(fabric.advance_clock_if_idle(at(10)));
        fabric.pif_ram_cpu_write_w(60, 0x08).unwrap();
        assert_eq!(fabric.pif_ram_cpu_read_w(60), 0x08);
        assert_eq!(fabric.si_status() & 3, 3);
        assert_eq!(fabric.next_deadline(), Some(at(15)));

        assert!(fabric.advance_to(at(14), &mut rdram).unwrap().is_empty());
        assert_eq!(fabric.pif_ram_cpu_read_w(60), 0x08);
        assert_eq!(fabric.si_status() & 3, 3);
        assert_eq!(
            fabric.advance_to(at(15), &mut rdram).unwrap(),
            vec![DeviceNotification::PifControlComplete {
                command: PifControlCommand::TerminateBoot,
                interrupt: InterruptOccurrence {
                    source: InterruptSource::Si,
                    at: at(15),
                    event_sequence: 0,
                },
            }]
        );
        assert_eq!(fabric.pif_ram_cpu_read_w(60), 0);
        assert_eq!(fabric.si_status(), 1 << 12);
        assert!(fabric.interrupt_pending(InterruptSource::Si));

        assert_eq!(
            fabric
                .trace()
                .iter()
                .map(|event| (event.at, event.kind))
                .collect::<Vec<_>>(),
            vec![
                (
                    at(10),
                    DeviceTraceKind::PifControlStarted(PifControlCommand::TerminateBoot),
                ),
                (
                    at(15),
                    DeviceTraceKind::PifControlComplete(PifControlCommand::TerminateBoot),
                ),
                (at(15), DeviceTraceKind::SiBusyCleared),
                (
                    at(15),
                    DeviceTraceKind::MiInterruptRaised(InterruptSource::Si),
                ),
                (
                    at(15),
                    DeviceTraceKind::NotificationReady(
                        DeviceNotification::PifControlComplete {
                            command: PifControlCommand::TerminateBoot,
                            interrupt: InterruptOccurrence {
                                source: InterruptSource::Si,
                                at: at(15),
                                event_sequence: 0,
                            },
                        },
                    ),
                ),
            ]
        );

        fabric.write_mmio(SI_STATUS_REG, 0).unwrap();
        assert_eq!(fabric.si_status(), 0);
    }

    #[test]
    fn direct_pif_and_si_dma_reject_both_overlap_directions_without_replacing_owner() {
        let request = SiDmaRequest {
            kind: SiDmaKind::PifToDram,
            dram_addr: RdramAddr::from_offset(0x40),
        };
        let mut dma_first = fabric();
        dma_first.start_si_dma(request).unwrap();
        assert_eq!(
            dma_first.pif_ram_cpu_write_w(60, 0x08),
            Err(DeviceFault::SiBusy)
        );
        assert_eq!(dma_first.pending_si_request(), Some(request));
        assert_eq!(dma_first.pif_ram_cpu_read_w(60), 0);

        let mut control_first = fabric();
        control_first.set_pif_control_latency(Cycles::new(5));
        control_first.pif_ram_cpu_write_w(60, 0x08).unwrap();
        assert_eq!(control_first.start_si_dma(request), Err(DeviceFault::SiBusy));
        assert_eq!(control_first.pending_si_request(), None);
        assert_eq!(control_first.next_deadline(), Some(at(5)));
        assert_eq!(
            control_first.pif_ram_cpu_write_w(0, 0x1122_3344),
            Err(DeviceFault::SiBusy)
        );
        assert_eq!(control_first.pif_ram_cpu_read_w(0), 0);
    }

    #[test]
    fn hw2c_direct_pif_masks_control_before_commit() {
        for control in 0..=255 {
            let mut f = fabric();
            f.pif_ram_cpu_write_w(60, 0x11223300 | control).unwrap();
            assert_eq!(f.pif_ram_cpu_read_w(60), 0x11223300 | (control & 8));
            assert!(f.next_deadline().is_some());
        }

        let mut overflow = fabric();
        overflow.set_pif_control_latency(Cycles::new(5));
        assert!(overflow.advance_clock_if_idle(at(u64::MAX - 2)));
        assert_eq!(
            overflow.pif_ram_cpu_write_w(60, 0x08),
            Err(DeviceFault::DeadlineOverflow)
        );
        assert_eq!(overflow.pif_ram_cpu_read_w(60), 0);
        assert_eq!(overflow.next_deadline(), None);
    }


    #[test]
    fn sp_rectangular_dma_is_aligned_timed_and_replaces_imem_once() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        rdram.dma_write_bytes(0x20, &[0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17]);
        rdram.dma_write_bytes(0x30, &[0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27]);

        fabric.write_mmio(SP_MEM_ADDR_REG, 0x1003).unwrap();
        fabric.write_mmio(SP_DRAM_ADDR_REG, 0x23).unwrap();
        let encoded = (8 << 20) | (1 << 12);
        fabric.write_mmio(SP_RD_LEN_REG, encoded).unwrap();
        assert_eq!(fabric.read_mmio(SP_DMA_BUSY_REG).unwrap(), 1);
        assert_eq!(
            fabric.read_mmio(SP_STATUS_REG).unwrap() & SP_STATUS_DMA_BUSY,
            SP_STATUS_DMA_BUSY
        );
        assert_eq!(fabric.snapshot().sp_imem_generation, 0);

        assert!(fabric
            .advance_to(at(14), &mut rdram)
            .unwrap()
            .is_empty());
        assert_eq!(
            fabric
                .rsp_memory()
                .read_bytes(RspMemAddr::from_register(0x1000), 16)
                .unwrap(),
            [0; 16]
        );

        assert!(fabric
            .advance_to(at(15), &mut rdram)
            .unwrap()
            .is_empty());
        assert_eq!(
            fabric
                .rsp_memory()
                .read_bytes(RspMemAddr::from_register(0x1000), 16)
                .unwrap(),
            [
                0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25,
                0x26, 0x27,
            ]
        );
        assert_eq!(fabric.snapshot().sp_imem_generation, 1);
        assert_eq!(fabric.read_mmio(SP_DMA_BUSY_REG).unwrap(), 0);
    }


    #[test]
    fn hw2c_sp_dma_pending_slot_starts_before_busy_can_clear() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        rdram.dma_write_bytes(0x20, &[1; 8]);
        rdram.dma_write_bytes(0x30, &[2; 8]);

        fabric.write_mmio(SP_MEM_ADDR_REG, 0).unwrap();
        fabric.write_mmio(SP_DRAM_ADDR_REG, 0x20).unwrap();
        fabric.write_mmio(SP_RD_LEN_REG, 7).unwrap();
        fabric.write_mmio(SP_MEM_ADDR_REG, 8).unwrap();
        fabric.write_mmio(SP_DRAM_ADDR_REG, 0x30).unwrap();
        fabric.write_mmio(SP_RD_LEN_REG, 7).unwrap();
        assert_eq!(fabric.read_mmio(SP_DMA_FULL_REG).unwrap(), 1);
        for reg in [SP_RD_LEN_REG, SP_WR_LEN_REG] {
            let before = fabric.snapshot();
            fabric.write_mmio(reg, 31).unwrap();
            assert_eq!(fabric.snapshot(), before);
        }

        fabric.advance_to(at(14), &mut rdram).unwrap();
        assert_eq!(fabric.read_mmio(SP_DMA_BUSY_REG).unwrap(), 1);
        assert_eq!(fabric.read_mmio(SP_DMA_FULL_REG).unwrap(), 0);
        assert_eq!(
            fabric
                .rsp_memory()
                .read_bytes(RspMemAddr::from_register(0), 16)
                .unwrap(),
            [1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        fabric.advance_to(at(28), &mut rdram).unwrap();
        assert_eq!(fabric.read_mmio(SP_DMA_BUSY_REG).unwrap(), 0);
        assert_eq!(
            fabric
                .rsp_memory()
                .read_bytes(RspMemAddr::from_register(0), 16)
                .unwrap(),
            [1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2]
        );
        assert_eq!(
            fabric
                .trace()
                .iter()
                .filter(|event| matches!(event.kind, DeviceTraceKind::SpDmaBusyCleared))
                .count(),
            1
        );
    }


    fn sp_dma_registers(fabric: &mut DeviceFabric<InMemoryRom, TestTiming>) -> [u32; 4] {
        [SP_MEM_ADDR_REG, SP_DRAM_ADDR_REG, SP_RD_LEN_REG, SP_WR_LEN_REG]
            .map(|register| fabric.read_mmio(register).unwrap())
    }

    /// nemu64-test's "spmem: DMA" tests read these after each transfer. What
    /// they read before and during one is n64brew's RSP Interface.
    #[test]
    fn sp_dma_registers_read_the_transfer_and_not_the_last_write() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        assert_eq!(sp_dma_registers(&mut fabric), [0; 4]);
        fabric.write_mmio(SP_MEM_ADDR_REG, 0x1003).unwrap();
        fabric.write_mmio(SP_DRAM_ADDR_REG, 0xff00_0023).unwrap();
        assert_eq!(sp_dma_registers(&mut fabric), [0; 4]);

        // Two rows of eight bytes, eight apart: the low three bits of SKIP and
        // of the length do not count.
        let started = [0x1000, 0x20, 0x0080_1000, 0x0080_1000];
        let ended = [0x1010, 0x38, 0x0080_0ff8, 0x0080_0ff8];
        fabric.write_mmio(SP_RD_LEN_REG, 0x00f0_1003).unwrap();
        assert_eq!(sp_dma_registers(&mut fabric), started);
        fabric.advance_to(at(15), &mut rdram).unwrap();
        assert_eq!(sp_dma_registers(&mut fabric), ended);

        // A length alone repeats from the last addresses written. What is
        // written during it waits for it.
        fabric.write_mmio(SP_RD_LEN_REG, 0x00f0_1003).unwrap();
        fabric.write_mmio(SP_MEM_ADDR_REG, 0x0ff8).unwrap();
        fabric.write_mmio(SP_DRAM_ADDR_REG, 0x40).unwrap();
        fabric.write_mmio(SP_WR_LEN_REG, 0x000f).unwrap();
        assert_eq!(sp_dma_registers(&mut fabric), started);
        fabric.advance_to(at(30), &mut rdram).unwrap();
        assert_eq!(sp_dma_registers(&mut fabric), [0x0ff8, 0x40, 8, 8]);
        fabric.advance_to(at(45), &mut rdram).unwrap();
        assert_eq!(sp_dma_registers(&mut fabric), [0x0008, 0x50, 0xff8, 0xff8]);

        // The last address of RDRAM's 24 bits is followed by the first.
        fabric.write_mmio(SP_DRAM_ADDR_REG, 0x00ff_fff8).unwrap();
        fabric.write_mmio(SP_RD_LEN_REG, 7).unwrap();
        fabric.advance_to(at(59), &mut rdram).unwrap();
        assert_eq!(sp_dma_registers(&mut fabric), [0x0000, 0, 0xff8, 0xff8]);
    }

    #[test]
    fn sp_dma_skip_ignores_its_low_three_bits() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        let sent: Vec<u8> = (1..=0x40).collect();
        rdram.dma_write_bytes(0, &sent);
        fabric.write_mmio(SP_RD_LEN_REG, 0x00f0_1007).unwrap();
        fabric.advance_to(at(15), &mut rdram).unwrap();
        assert_eq!(
            fabric.rsp_memory().bank(RspMemoryBank::Dmem)[..16],
            [&sent[..8], &sent[16..24]].concat()
        );
        fabric.write_mmio(SP_WR_LEN_REG, 0x00f0_1007).unwrap();
        rdram.dma_write_bytes(0, &[0; 0x20]);
        fabric.advance_to(at(30), &mut rdram).unwrap();
        let mut rows = [0; 0x20];
        rows[..8].copy_from_slice(&sent[..8]);
        rows[16..24].copy_from_slice(&sent[16..24]);
        assert_eq!(rdram.dma_read_bytes_flat(0, 0x20), rows);
    }

    #[test]
    fn sp_task_load_leaves_the_registers_of_the_boot_transfer() {
        for (boot_size, mem_addr) in [(0xd0, 0x10d0), (0xcc, 0x10d0), (0x1000, 0x1000)] {
            let mut fabric = fabric();
            let rdram = Rdram::new(0x4000);
            let header = crate::rsp::OsTaskHeader {
                ucode_boot: 0x8000_2000,
                ucode_boot_size: boot_size,
                ..Default::default()
            };
            fabric
                .admit_sp_task(&rdram, RdramAddr::from_offset(0x100), header)
                .unwrap();
            let end = 0x2000 + boot_size.next_multiple_of(8);
            assert_eq!(
                sp_dma_registers(&mut fabric),
                [mem_addr, end, 0xff8, 0xff8],
                "{boot_size:#x}"
            );
        }
    }

    #[test]
    fn cpu_sp_memory_pc_status_semaphore_and_write_dma_share_one_state() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);

        fabric
            .write_mmio(MmioAddr::new(0xA400_0040), 0xDEAD_BEEF)
            .unwrap();
        assert_eq!(
            fabric.read_mmio(MmioAddr::new(0xA400_0040)).unwrap(),
            0xDEAD_BEEF
        );
        fabric.write_mmio(SP_PC_REG, 0x1ABC).unwrap();
        assert_eq!(fabric.read_mmio(SP_PC_REG).unwrap(), 0x0ABC);
        assert_eq!(fabric.read_mmio(SP_SEMAPHORE_REG).unwrap(), 0);
        assert_eq!(fabric.read_mmio(SP_SEMAPHORE_REG).unwrap(), 1);
        for value in [0, 1, u32::MAX] {
            fabric.write_mmio(SP_SEMAPHORE_REG, value).unwrap();
            assert_eq!(fabric.read_mmio(SP_SEMAPHORE_REG).unwrap(), 0, "{value:#x}");
        }

        fabric
            .write_mmio(SP_STATUS_REG, (1 << 0) | SP_SET_YIELD)
            .unwrap();
        assert_eq!(fabric.read_mmio(SP_STATUS_REG).unwrap(), SP_STATUS_YIELD);
        fabric.write_mmio(SP_MEM_ADDR_REG, 0x40).unwrap();
        fabric.write_mmio(SP_DRAM_ADDR_REG, 0x80).unwrap();
        fabric.write_mmio(SP_WR_LEN_REG, 7).unwrap();
        fabric.advance_to(at(14), &mut rdram).unwrap();
        assert_eq!(
            rdram.dma_read_bytes_flat(0x80, 8),
            [0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 0, 0]
        );
    }

    /// nemu64-test's "spmem: DMA (nowhere) -> IMEM", and the RSP's own rule.
    #[test]
    fn sp_dma_past_installed_rdram_reads_zero_and_drops_writes() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x1000);
        rdram.dma_write_bytes(0xff8, &[0x11; 8]);
        let transfer = |fabric: &mut DeviceFabric<_, _>, rdram: &mut Rdram, dram, length, by| {
            fabric.write_mmio(SP_MEM_ADDR_REG, 0x100).unwrap();
            fabric.write_mmio(SP_DRAM_ADDR_REG, dram).unwrap();
            fabric.write_mmio(length, 15).unwrap();
            fabric.advance_to(at(by), rdram).unwrap();
        };
        let dmem = |fabric: &DeviceFabric<InMemoryRom, TestTiming>| {
            fabric.rsp_memory().bank(RspMemoryBank::Dmem)[0x100..0x110].to_vec()
        };
        transfer(&mut fabric, &mut rdram, 0xff8, SP_RD_LEN_REG, 100);
        assert_eq!(dmem(&fabric), [[0x11; 8], [0; 8]].concat());

        rdram.dma_write_bytes(0xff8, &[0x22; 8]);
        transfer(&mut fabric, &mut rdram, 0xff8, SP_WR_LEN_REG, 200);
        assert_eq!(rdram.dma_read_bytes_flat(0xff8, 8), [0x11; 8]);

        for (address, by) in [(0x1000, 300), (0x00c0_0000, 500)] {
            rdram.dma_write_bytes(0, &[0x33; 16]);
            transfer(&mut fabric, &mut rdram, 0, SP_RD_LEN_REG, by);
            assert_eq!(dmem(&fabric), [0x33; 16]);
            transfer(&mut fabric, &mut rdram, address, SP_WR_LEN_REG, by + 50);
            transfer(&mut fabric, &mut rdram, address, SP_RD_LEN_REG, by + 100);
            assert_eq!(dmem(&fabric), [0; 16], "{address:#x}");
            assert_eq!(rdram.dma_read_bytes_flat(0, 16), [0x33; 16]);
        }
    }

    /// nemu64-test's "spmem: DMA RDRAM -> IMEM (overflow)" and its siblings.
    #[test]
    fn sp_dma_wraps_inside_its_memory_bank() {
        for (bank, other) in [
            (RspMemoryBank::Dmem, RspMemoryBank::Imem),
            (RspMemoryBank::Imem, RspMemoryBank::Dmem),
        ] {
            let mut fabric = fabric();
            let mut rdram = Rdram::new(0x4000);
            let sent: Vec<u8> = (1..=32).collect();
            rdram.dma_write_bytes(0x40, &sent);
            let start = RspMemAddr::from_parts(bank, 0xff0);
            fabric.write_mmio(SP_MEM_ADDR_REG, start.get().into()).unwrap();
            fabric.write_mmio(SP_DRAM_ADDR_REG, 0x40).unwrap();
            fabric.write_mmio(SP_RD_LEN_REG, 31).unwrap();
            fabric.advance_to(at(18), &mut rdram).unwrap();
            let memory = fabric.rsp_memory();
            assert_eq!(memory.bank(bank)[0xff0..], sent[..16]);
            assert_eq!(memory.bank(bank)[..0x12], [&sent[16..], &[0, 0]].concat());
            assert_eq!(memory.bank(other), &[0; RSP_MEMORY_BANK_SIZE]);

            // Two rows of all of the bank, from its middle.
            let start = RspMemAddr::from_parts(bank, 0xff8);
            fabric.write_mmio(SP_MEM_ADDR_REG, start.get().into()).unwrap();
            fabric.write_mmio(SP_DRAM_ADDR_REG, 0x1000).unwrap();
            fabric.write_mmio(SP_WR_LEN_REG, 0x1fff).unwrap();
            fabric.advance_to(at(2000), &mut rdram).unwrap();
            for row in [0x1000, 0x2000] {
                assert_eq!(rdram.dma_read_bytes_flat(row, 24), sent[8..]);
            }
        }
    }


    #[test]
    fn graphics_task_completes_sp_then_dp_on_distinct_guest_cycles() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        fabric
            .start_rcp_task(RcpTaskCompletionPlan::SpThenDpFullSync)
            .unwrap();
        assert!(fabric.snapshot().sp_busy);
        assert!(fabric.snapshot().dp_busy);
        assert!(fabric
            .advance_to(at(0), &mut rdram)
            .unwrap()
            .is_empty());

        let sp = fabric.advance_to(at(1), &mut rdram).unwrap();
        assert_eq!(
            sp,
            vec![DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Sp)]
        );
        assert!(!fabric.snapshot().sp_busy);
        assert!(fabric.snapshot().dp_busy);
        assert!(fabric.interrupt_pending(InterruptSource::Sp));
        assert!(!fabric.interrupt_pending(InterruptSource::Dp));

        let dp = fabric.advance_to(at(2), &mut rdram).unwrap();
        assert_eq!(
            dp,
            vec![DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Dp)]
        );
        assert!(!fabric.snapshot().dp_busy);
        assert!(fabric.interrupt_pending(InterruptSource::Dp));
    }


    #[test]
    fn task_without_dp_full_sync_completes_sp_only() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        fabric
            .start_rcp_task(RcpTaskCompletionPlan::SpOnly)
            .unwrap();
        assert!(fabric.snapshot().sp_busy);
        assert!(!fabric.snapshot().dp_busy);

        assert_eq!(
            fabric.advance_to(at(1), &mut rdram).unwrap(),
            vec![DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Sp)]
        );
        assert!(!fabric.interrupt_pending(InterruptSource::Dp));
        assert!(fabric
            .advance_to(at(2), &mut rdram)
            .unwrap()
            .is_empty());
    }


    #[test]
    fn rcp_history_correlates_busy_rejection_with_the_original_completion() {
        use crate::rcp_trace::{self, Event, SpEdge};
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        rcp_trace::start(64, 0..0, 0);
        fabric.write_sp_status(SP_CLR_HALT);
        fabric.start_rcp_task_with_latency(RcpTaskCompletionPlan::SpOnly, Cycles::new(5)).unwrap();
        assert_eq!(fabric.start_rcp_task(RcpTaskCompletionPlan::SpOnly), Err(DeviceFault::SpBusy));
        fabric.advance_to(at(5), &mut rdram).unwrap();
        let history = rcp_trace::finish().unwrap();
        assert!(matches!(history.records[1].event, Event::Sp {
            edge: SpEdge::AfterWrite, command: Some(SP_CLR_HALT), status, ..
        } if status & SP_STATUS_HALT == 0));
        let edges: Vec<_> = history.records.iter().filter_map(|record| match record.event {
            Event::Sp { edge, token: Some(token), .. } => Some((edge, token, record.master)),
            _ => None,
        }).collect();
        let token = edges[0].1;
        assert_eq!(edges, [
            (SpEdge::Kick, token, 0),
            (SpEdge::Schedule, token, 0),
            (SpEdge::BusyLatency, token, 0),
            (SpEdge::Complete, token, 5),
        ]);
        assert!(history.records.iter().any(|record| matches!(record.event,
            Event::Deadline { token: id, at: 5 } if id == token
        )));
    }

    #[test]
    fn chunked_rcp_task_is_busy_without_a_fabricated_completion_deadline() {
        let mut fabric = fabric();
        fabric.begin_rcp_task().unwrap();
        assert!(fabric.snapshot().sp_busy);
        assert_eq!(fabric.next_deadline(), None);

        fabric
            .finish_rcp_task(RcpTaskCompletionPlan::SpOnly, Cycles::new(2))
            .unwrap();
        assert_eq!(fabric.next_deadline(), Some(at(2)));
        assert_eq!(
            fabric.finish_rcp_task(RcpTaskCompletionPlan::SpOnly, Cycles::new(1)),
            Err(DeviceFault::SpBusy),
            "one in-flight task token may acquire only one completion event"
        );
    }

    #[test]
    fn sp_halt_wait_names_what_a_halt_poll_is_waiting_on() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::Halted);

        fabric.begin_rcp_task().unwrap();
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::RunningUnscheduled);
        fabric
            .finish_rcp_task(RcpTaskCompletionPlan::SpOnly, Cycles::new(5))
            .unwrap();
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::CompletesAt(at(5)));
        fabric.advance_to(at(5), &mut rdram).unwrap();
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::Halted);

        fabric.write_sp_status(1 << 0);
        assert!(matches!(
            fabric.sp_halt_wait(),
            SpHaltWait::NoTaskInFlight { status } if status & SP_STATUS_HALT == 0
        ));
    }

    #[test]
    fn raw_sp_set_halt_cancels_in_flight_sp_completion_and_signals() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        fabric
            .start_rcp_task_with_signals(
                RcpTaskCompletionPlan::SpOnly,
                Cycles::new(10),
                &[SpSignalWrite {
                    offset: Cycles::new(4),
                    command: SP_SET_YIELDED,
                }],
            )
            .unwrap();
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::CompletesAt(at(10)));

        // CPU force-halts the RSP before its scheduled completion.
        assert_eq!(
            fabric.write_mmio(SP_STATUS_REG, 1 << 1).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::Halted);
        assert_eq!(fabric.next_deadline(), None);

        // Advancing past the canceled deadlines must not apply stale signals or raise SP.
        assert!(fabric.advance_to(at(10), &mut rdram).unwrap().is_empty());
        assert_eq!(fabric.sp_status() & SP_STATUS_YIELDED, 0);
        assert!(!fabric.interrupt_pending(InterruptSource::Sp));

        // A subsequent clear-halt starts a new task cleanly without SpBusy.
        assert_eq!(
            fabric.write_mmio(SP_STATUS_REG, 1 << 0).unwrap(),
            DeviceMmioWriteEffect::RspStartRequested { pc: 0 }
        );
        fabric
            .start_rcp_task_with_signals(RcpTaskCompletionPlan::SpOnly, Cycles::new(5), &[])
            .unwrap();
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::CompletesAt(at(15)));
    }

    /// The interpreter's registers at BREAK have HALT set. They are committed when a
    /// waiting task goes on, before the cycles that it still takes.
    #[test]
    fn a_begun_task_runs_until_its_completion_whatever_its_registers_say() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        fabric.begin_rcp_task().unwrap();
        fabric.commit_rsp_execution_state(0x20, SP_STATUS_HALT | SP_STATUS_BROKE);
        fabric.finish_rcp_task(RcpTaskCompletionPlan::SpOnly, Cycles::new(5)).unwrap();
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::CompletesAt(at(5)));
        fabric.advance_to(at(4), &mut rdram).unwrap();
        assert_eq!(fabric.sp_status(), 0);
        fabric.advance_to(at(5), &mut rdram).unwrap();
        assert_eq!(fabric.sp_status(), SP_STATUS_HALT | SP_STATUS_BROKE);
    }

    #[test]
    fn a_task_that_halts_itself_sets_halt_alone_and_still_completes_the_dp() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        fabric
            .start_rcp_task_with_latency(
                RcpTaskCompletionPlan::SpThenDpFullSync.by_self_halt(),
                Cycles::new(5),
            )
            .unwrap();
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::CompletesAt(at(5)));
        assert_eq!(
            fabric.finish_rcp_task(RcpTaskCompletionPlan::SpOnly, Cycles::new(1)),
            Err(DeviceFault::SpBusy)
        );
        assert!(fabric.advance_to(at(4), &mut rdram).unwrap().is_empty());
        assert_eq!(fabric.sp_status(), 0);
        assert!(fabric.advance_to(at(5), &mut rdram).unwrap().is_empty());
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::Halted);
        assert_eq!(fabric.sp_status(), SP_STATUS_HALT);
        assert_eq!(
            fabric.advance_to(at(6), &mut rdram).unwrap(),
            [DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Dp)]
        );
        assert!(fabric.interrupt_pending(InterruptSource::Dp));
        assert!(!fabric.interrupt_pending(InterruptSource::Sp));
        assert_eq!(fabric.sp_status(), SP_STATUS_HALT);
    }

    #[test]
    fn sp_status_ignores_a_pair_with_both_bits_set() {
        let mut fabric = fabric();
        let pairs = [(5, SP_STATUS_SINGLE_STEP), (7, SP_STATUS_INTERRUPT_ON_BREAK)]
            .into_iter()
            .chain((0..8).map(|signal| (9 + 2 * signal, SP_STATUS_SIGNAL_0 << signal)));
        for (clear_bit, state) in pairs {
            let (clear, set) = (1 << clear_bit, 2 << clear_bit);
            for (command, expected) in
                [(set, state), (clear | set, state), (clear, 0), (clear | set, 0)]
            {
                fabric.write_mmio(SP_STATUS_REG, command).unwrap();
                assert_eq!(fabric.sp_status() & state, expected, "command {command:#x}");
            }
        }
    }

    #[test]
    fn sp_status_conflicting_halt_and_intr_pairs_are_noops_from_both_states() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);

        // Initial state: HALT=1, MI_INTR.SP=0.
        assert_ne!(fabric.sp_status() & SP_STATUS_HALT, 0);
        assert!(!fabric.interrupt_pending(InterruptSource::Sp));

        // Conflicting CLR_HALT | SET_HALT preserves HALT=1 and does not start RSP.
        assert_eq!(
            fabric
                .write_mmio(SP_STATUS_REG, SP_CLR_HALT | SP_SET_HALT)
                .unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_ne!(fabric.sp_status() & SP_STATUS_HALT, 0);

        // Conflicting CLR_INTR | SET_INTR preserves MI_INTR.SP=0.
        assert_eq!(
            fabric
                .write_mmio(SP_STATUS_REG, SP_CLR_INTR | SP_SET_INTR)
                .unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert!(!fabric.interrupt_pending(InterruptSource::Sp));

        // Move to opposite states: HALT=0 (with in-flight SP task), MI_INTR.SP=1.
        assert_eq!(
            fabric.write_mmio(SP_STATUS_REG, SP_CLR_HALT | SP_SET_INTR).unwrap(),
            DeviceMmioWriteEffect::RspStartRequested { pc: 0 }
        );
        assert_eq!(fabric.sp_status() & SP_STATUS_HALT, 0);
        assert!(fabric.interrupt_pending(InterruptSource::Sp));
        fabric
            .start_rcp_task_with_signals(
                RcpTaskCompletionPlan::SpOnly,
                Cycles::new(10),
                &[SpSignalWrite {
                    offset: Cycles::new(4),
                    command: SP_CLR_INTR | SP_SET_INTR,
                }],
            )
            .unwrap();

        // Conflicting CLR_HALT | SET_HALT while running preserves HALT=0 and keeps pending_sp.
        assert_eq!(
            fabric
                .write_mmio(SP_STATUS_REG, SP_CLR_HALT | SP_SET_HALT)
                .unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(fabric.sp_status() & SP_STATUS_HALT, 0);
        assert_eq!(fabric.sp_halt_wait(), SpHaltWait::CompletesAt(at(10)));

        // Conflicting CLR_INTR | SET_INTR while pending preserves MI_INTR.SP=1.
        assert_eq!(
            fabric
                .write_mmio(SP_STATUS_REG, SP_CLR_INTR | SP_SET_INTR)
                .unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert!(fabric.interrupt_pending(InterruptSource::Sp));

        // Deferred SpSignal replay with CLR_INTR | SET_INTR also preserves MI_INTR.SP=1.
        fabric.advance_to(at(4), &mut rdram).unwrap();
        assert!(fabric.interrupt_pending(InterruptSource::Sp));

        // Clear then verify deferred/immediate SET -> CLR -> SET sequence.
        fabric.write_sp_status(SP_CLR_INTR);
        assert!(!fabric.interrupt_pending(InterruptSource::Sp));
        fabric.write_sp_status(SP_SET_INTR);
        assert!(fabric.interrupt_pending(InterruptSource::Sp));
        fabric.write_sp_status(SP_CLR_INTR);
        assert!(!fabric.interrupt_pending(InterruptSource::Sp));
        fabric.write_sp_status(SP_SET_INTR);
        assert!(fabric.interrupt_pending(InterruptSource::Sp));
    }

    #[test]
    fn raw_dp_full_sync_completes_dp_without_starting_sp() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        let schedule = fabric.start_dp_full_sync(Cycles::new(3)).unwrap();
        assert_eq!(schedule.deadline(), at(3));
        assert!(!fabric.snapshot().sp_busy);
        assert!(fabric.snapshot().dp_busy);
        assert!(fabric
            .advance_to(at(2), &mut rdram)
            .unwrap()
            .is_empty());

        assert_eq!(
            fabric.advance_to(at(3), &mut rdram).unwrap(),
            vec![DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Dp)]
        );
        assert!(!fabric.interrupt_pending(InterruptSource::Sp));
        assert!(fabric.interrupt_pending(InterruptSource::Dp));
    }


    #[test]
    fn second_raw_dp_full_sync_rejects_without_replacing_pending_completion() {
        let mut fabric = fabric();
        fabric.start_dp_full_sync(Cycles::new(3)).unwrap();
        let before = fabric.evidence_snapshot();

        assert_eq!(
            fabric.start_dp_full_sync(Cycles::new(1)),
            Err(DeviceFault::DpBusy)
        );
        assert_eq!(fabric.evidence_snapshot(), before);

        let mut rdram = Rdram::new(0x100);
        assert!(fabric
            .advance_to(at(1), &mut rdram)
            .unwrap()
            .is_empty());
        assert_eq!(
            fabric.advance_to(at(3), &mut rdram).unwrap(),
            vec![DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Dp)]
        );
    }


    /// The reserve half of the FullSync two-phase contract raises nothing.
    ///
    /// This is the evidence behind `RawDpcIrCapability::
    /// TransactionalTmemFillFullSyncSiteOnly`'s nonclaim and behind the
    /// `Clear`/`Clear` boundary the ABI producer supplies: a successful
    /// `preflight_dp_full_sync` leaves the DP interrupt line down, the slot
    /// free, no event scheduled, and the evidence snapshot byte-identical.
    /// A renderer that has only reserved therefore has nothing to observe,
    /// and a boundary claiming `interrupt_after == Asserted` off the back of
    /// one would be fabricating an edge this test proves does not exist.
    #[test]
    fn preflight_dp_full_sync_reserves_without_raising_scheduling_or_consuming_the_slot() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        let before = fabric.evidence_snapshot();

        fabric.preflight_dp_full_sync(Cycles::new(3)).unwrap();

        // Nonmutating: no interrupt, no busy slot, no recorded evidence.
        assert!(!fabric.interrupt_pending(InterruptSource::Dp));
        assert!(!fabric.snapshot().dp_busy);
        assert_eq!(fabric.evidence_snapshot(), before);

        // No event was scheduled, so advancing well past any deadline the
        // commit half would have used still produces nothing.
        assert!(fabric
            .advance_to(at(10), &mut rdram)
            .unwrap()
            .is_empty());
        assert!(!fabric.interrupt_pending(InterruptSource::Dp));

        // The slot the reserve proved free is still free: the commit half
        // succeeds afterwards, and only then does the interrupt arrive.
        fabric.start_dp_full_sync(Cycles::new(3)).unwrap();
        assert!(fabric.snapshot().dp_busy);
        assert!(!fabric.interrupt_pending(InterruptSource::Dp));
        assert_eq!(
            fabric.advance_to(at(13), &mut rdram).unwrap(),
            vec![DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Dp)]
        );
        assert!(fabric.interrupt_pending(InterruptSource::Dp));
    }

    /// The reserve half rejects an occupied slot, which is what lets a
    /// renderer be turned away before it observes or changes guest memory.
    #[test]
    fn preflight_dp_full_sync_rejects_an_occupied_slot_without_disturbing_it() {
        let mut fabric = fabric();
        fabric.start_dp_full_sync(Cycles::new(3)).unwrap();
        let before = fabric.evidence_snapshot();

        assert_eq!(
            fabric.preflight_dp_full_sync(Cycles::new(1)),
            Err(DeviceFault::DpBusy)
        );
        assert_eq!(fabric.evidence_snapshot(), before);
        assert!(fabric.snapshot().dp_busy);
    }


    #[test]
    fn pi_channel_serializes_requests_and_time_never_moves_backward() {
        let mut fabric = fabric();
        let request = PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0x20),
            device: PiDeviceAddress::RomOffset(0x10),
            len: 4,
        };
        fabric.start_pi_dma(request).unwrap();
        assert_eq!(fabric.start_pi_dma(request), Err(DeviceFault::PiBusy));

        let mut rdram = Rdram::new(0x100);
        fabric.advance_to(at(12), &mut rdram).unwrap();
        assert_eq!(
            fabric.advance_to(at(11), &mut rdram),
            Err(DeviceFault::TimeWentBack {
                now: at(12),
                requested: at(11),
            })
        );
    }


    #[test]
    fn unknown_or_unaligned_registers_fail_loudly() {
        let mut fabric = fabric();
        assert_eq!(
            fabric.read_mmio(MmioAddr::new(0xA460_0001)),
            Err(DeviceFault::UnalignedMmio {
                addr: MmioAddr::new(0xA460_0001)
            })
        );
        assert_eq!(
            fabric.write_mmio(MmioAddr::new(0xA460_003C), 7),
            Err(DeviceFault::UnmodeledMmioWrite {
                addr: MmioAddr::new(0xA460_003C),
                value: 7,
            })
        );
    }


    #[test]
    fn pi_domain_registers_are_the_timing_models_typed_input() {
        let mut fabric = fabric();
        fabric.write_mmio(PI_DOM2_LAT_REG, 0x105).unwrap();
        fabric.write_mmio(PI_DOM2_PWD_REG, 0x20C).unwrap();
        fabric.write_mmio(PI_DOM2_PGS_REG, 0x1D).unwrap();
        fabric.write_mmio(PI_DOM2_RLS_REG, 0x6).unwrap();

        assert_eq!(
            fabric.pi_domain_timing(PiDomain::Domain2),
            PiDomainTiming {
                latency: 0x05,
                pulse_width: 0x0C,
                page_size: 0x0D,
                release: 0x02,
            }
        );
        assert_eq!(fabric.read_mmio(PI_DOM2_LAT_REG).unwrap(), 0x05);
        assert_eq!(fabric.read_mmio(PI_DOM2_PWD_REG).unwrap(), 0x0C);
        assert_eq!(fabric.read_mmio(PI_DOM2_PGS_REG).unwrap(), 0x0D);
        assert_eq!(fabric.read_mmio(PI_DOM2_RLS_REG).unwrap(), 0x02);

        assert_eq!(
            PiDmaRequest {
                direction: DmaDirection::ToRdram,
                dram_addr: RdramAddr::from_offset(0),
                device: PiDeviceAddress::SramOffset(0),
                len: 2,
            }
            .domain(),
            PiDomain::Domain2
        );
    }


    #[test]
    fn pi_reset_cancels_the_owned_completion_event() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0x100);
        fabric
            .start_pi_dma(PiDmaRequest {
                direction: DmaDirection::ToRdram,
                dram_addr: RdramAddr::from_offset(0x20),
                device: PiDeviceAddress::RomOffset(0x10),
                len: 4,
            })
            .unwrap();
        fabric.write_mmio(PI_STATUS_REG, 0b1).unwrap();

        assert_eq!(fabric.read_mmio(PI_STATUS_REG).unwrap(), 0);
        assert!(fabric
            .advance_to(at(12), &mut rdram)
            .unwrap()
            .is_empty());
        assert_eq!(rdram.read_w(RdramAddr::from_offset(0x20)), 0);
        assert!(!fabric.interrupt_pending(InterruptSource::Pi));
    }


    #[test]
    fn raw_pi_trace_names_starts_resets_and_only_live_completions() {
        use crate::device::pi_raw_trace::{capture, PiLengthRegister, PiRawTraceEvent};

        let written = PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0x20),
            device: PiDeviceAddress::RomOffset(0x10),
            len: 4,
        };
        let read = PiDmaRequest {
            direction: DmaDirection::FromRdram,
            dram_addr: RdramAddr::from_offset(0x20),
            device: PiDeviceAddress::SramOffset(0x10),
            len: 4,
        };
        let events = capture::events_during(|| {
            let mut fabric = fabric();
            let mut rdram = Rdram::new(0x100);
            fabric.write_mmio(PI_DRAM_ADDR_REG, 0x20).unwrap();
            fabric.write_mmio(PI_CART_ADDR_REG, 0x1000_0010).unwrap();
            fabric.write_mmio(PI_WR_LEN_REG, 3).unwrap();
            fabric.write_mmio(PI_STATUS_REG, 0b11).unwrap();
            assert!(fabric.advance_to(at(12), &mut rdram).unwrap().is_empty());

            fabric.write_mmio(PI_CART_ADDR_REG, 0x0800_0010).unwrap();
            fabric.write_mmio(PI_RD_LEN_REG, 3).unwrap();
            fabric.write_mmio(PI_STATUS_REG, 0b1).unwrap();

            fabric.start_pi_dma(written).unwrap();
            fabric.advance_to(at(24), &mut rdram).unwrap();
            fabric.write_mmio(PI_STATUS_REG, 0b10).unwrap();
        });
        assert_eq!(
            events,
            vec![
                PiRawTraceEvent::Start {
                    at: at(0),
                    register: PiLengthRegister::Write,
                    request: written,
                },
                PiRawTraceEvent::StatusCommand {
                    at: at(0),
                    value: 0b11,
                    aborted: Some(written),
                },
                PiRawTraceEvent::Start {
                    at: at(12),
                    register: PiLengthRegister::Read,
                    request: read,
                },
                PiRawTraceEvent::StatusCommand {
                    at: at(12),
                    value: 0b1,
                    aborted: Some(read),
                },
                PiRawTraceEvent::Complete {
                    at: at(24),
                    request: written,
                },
                PiRawTraceEvent::StatusCommand {
                    at: at(24),
                    value: 0b10,
                    aborted: None,
                },
            ]
        );
    }


    #[test]
    fn vi_half_line_interrupt_latches_mi_before_notification_and_ack_preserves_line() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0);
        fabric.write_mmio(VI_V_SYNC_REG, 525).unwrap();
        fabric.write_mmio(VI_INTR_REG, 100).unwrap();
        fabric.arm_vi(Cycles::new(1_000)).unwrap();

        assert!(fabric
            .advance_to(at(190), &mut rdram)
            .unwrap()
            .is_empty());
        assert_eq!(fabric.read_mmio(VI_CURRENT_REG).unwrap(), 98);

        let notifications = fabric.advance_to(at(191), &mut rdram).unwrap();
        assert_eq!(
            notifications,
            vec![DeviceNotification::ViRetrace {
                at: at(191)
            }]
        );
        assert_eq!(fabric.read_mmio(VI_CURRENT_REG).unwrap(), 100);
        assert!(fabric.interrupt_pending(InterruptSource::Vi));

        let tail = &fabric.trace()[fabric.trace().len() - 3..];
        assert_eq!(tail[0].kind, DeviceTraceKind::ViInterrupt);
        assert_eq!(
            tail[1].kind,
            DeviceTraceKind::MiInterruptRaised(InterruptSource::Vi)
        );
        assert_eq!(
            tail[2].kind,
            DeviceTraceKind::NotificationReady(DeviceNotification::ViRetrace {
                at: at(191)
            })
        );

        fabric.write_mmio(VI_CURRENT_REG, u32::MAX).unwrap();
        assert!(!fabric.interrupt_pending(InterruptSource::Vi));
        assert_eq!(fabric.read_mmio(VI_CURRENT_REG).unwrap(), 100);
    }


    #[test]
    fn television_standard_waits_for_programmed_vi_timing_registers() {
        let mut fabric = fabric();
        assert_eq!(fabric.configure_tv_type(TvType::Pal).unwrap(), None);
        assert_eq!(fabric.tv_type(), Some(TvType::Pal));
        assert_eq!(fabric.read_mmio(VI_INTR_REG).unwrap(), 0x3ff);
        assert_eq!(fabric.next_vi_deadline(), None);

        fabric.write_mmio(VI_STATUS_REG, 2).unwrap();
        fabric.write_mmio(VI_V_SYNC_REG, 525).unwrap();
        assert_eq!(fabric.vi_field_interval(), None);
        assert_eq!(fabric.next_vi_deadline(), None);
        fabric.write_mmio(VI_H_SYNC_REG, 3_093).unwrap();
        assert_eq!(
            fabric.vi_field_interval(),
            Some(Cycles::new(
                TvType::Pal.programmed_field_cycles(3_093, 525).unwrap()
            ))
        );
        assert_eq!(fabric.next_vi_deadline(), None);
        assert_eq!(fabric.snapshot().tv_type, Some(TvType::Pal));
    }


    #[test]
    fn repeated_vi_mode_writes_preserve_the_running_field_epoch() {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(0);
        fabric.configure_tv_type(TvType::Ntsc).unwrap();
        fabric.write_mmio(VI_STATUS_REG, 2).unwrap();
        fabric.write_mmio(VI_V_SYNC_REG, 525).unwrap();
        fabric.write_mmio(VI_H_SYNC_REG, 3_093).unwrap();
        fabric.write_mmio(VI_INTR_REG, 2).unwrap();
        let interval = fabric.vi_field_interval().unwrap();
        let first = fabric.next_vi_deadline().unwrap();
        fabric.advance_to(first, &mut rdram).unwrap();
        fabric.write_mmio(VI_CURRENT_REG, 0).unwrap();

        fabric.write_mmio(VI_V_SYNC_REG, 525).unwrap();
        fabric.write_mmio(VI_H_SYNC_REG, 3_093).unwrap();

        assert_eq!(
            fabric.next_vi_deadline(),
            Some(at(first.get() + interval.get()))
        );
    }


    /// `vi_output_height` is the presenter's authority for how many lines
    /// the guest actually scans out. Pinned against WM2000's measured
    /// registers -- H_START `0x006c02ec`, V_START `0x002501ff` -- which
    /// decode to a 640x237 output rectangle, the same values
    /// `fn64_render::ViActiveWindow` asserts for the identical words.
    ///
    /// 237, not 240: a presenter that assumes 240 blits three rows of RDRAM
    /// the game never rendered into, which is visible as an edge band.
    #[test]
    fn vi_output_height_decodes_the_programmed_half_line_interval() {
        const VI_H_START_REG: MmioAddr = MmioAddr::new(0xA440_0024);
        const VI_V_START_REG: MmioAddr = MmioAddr::new(0xA440_0028);

        let mut fabric = fabric();
        // Register initialization is not atomic: neither interval alone is
        // an active window.
        assert_eq!(fabric.vi_output_height(), None);
        fabric.write_mmio(VI_V_START_REG, 0x0025_01ff).unwrap();
        assert_eq!(
            fabric.vi_output_height(),
            None,
            "V_START alone is not an active window"
        );

        fabric.write_mmio(VI_H_START_REG, 0x006c_02ec).unwrap();
        // (0x1ff - 0x25) / 2 = (511 - 37) / 2 = 474 / 2 = 237.
        assert_eq!(
            fabric.vi_output_height(),
            Some(237),
            "WM2000's V_START programs 237 output lines, not 240"
        );

        // Derived a second, independent way from the raw half-line fields,
        // so a transcription slip in either expression is caught.
        let (start, end) = (0x25u32, 0x1ffu32);
        assert_eq!(fabric.vi_output_height(), Some((end - start) / 2));

        // A full 240-line window decodes to 240, so the accessor is not
        // simply biased low.
        fabric.write_mmio(VI_V_START_REG, (0x25 << 16) | 0x205).unwrap();
        assert_eq!(fabric.vi_output_height(), Some(240));

        // An ODD half-line interval must truncate, not round up: the
        // unpaired final half-line yields no output line (`ViActiveWindow`
        // floors it, matching paraLLEl-RDP's `(v_end - v_start) >> 1`).
        // `(end - start + 1) / 2` agrees on every even interval and would
        // otherwise be an invisible substitution.
        fabric.write_mmio(VI_V_START_REG, (0x25 << 16) | 0x204).unwrap();
        assert_eq!(
            fabric.vi_output_height(),
            Some(239),
            "an odd half-line interval truncates; it does not round up"
        );

        // Empty or reversed windows and a single half-line are inactive
        // images, exactly as `ViActiveWindow::try_from_registers` decodes them.
        fabric.write_mmio(VI_V_START_REG, (0x25 << 16) | 0x26).unwrap();
        assert_eq!(fabric.vi_output_height(), None, "single half-line");
        fabric.write_mmio(VI_V_START_REG, (0x1ff << 16) | 0x25).unwrap();
        assert_eq!(fabric.vi_output_height(), None, "reversed V");
        fabric.write_mmio(VI_V_START_REG, 0x0025_01ff).unwrap();
        fabric.write_mmio(VI_H_START_REG, 0x01ac_01ac).unwrap();
        assert_eq!(fabric.vi_output_height(), None, "empty H");
    }

    #[test]
    fn vi_current_and_field_follow_progressive_and_interlaced_half_line_sequences() {
        let mut progressive = fabric();
        let mut rdram = Rdram::new(0);
        progressive.write_mmio(VI_V_SYNC_REG, 525).unwrap();
        progressive.arm_vi(Cycles::new(1_000)).unwrap();

        progressive
            .advance_to(at(999), &mut rdram)
            .unwrap();
        assert_eq!(progressive.vi_field(), 0);
        assert_eq!(progressive.vi_current() & 1, 0);
        progressive
            .advance_to(at(1_000), &mut rdram)
            .unwrap();
        assert_eq!(progressive.vi_field(), 0);
        assert_eq!(progressive.vi_current(), 0);

        let mut interlaced = fabric();
        interlaced.write_mmio(VI_STATUS_REG, 1 << 6).unwrap();
        interlaced.write_mmio(VI_V_SYNC_REG, 524).unwrap();
        interlaced.arm_vi(Cycles::new(1_000)).unwrap();

        interlaced.advance_to(at(999), &mut rdram).unwrap();
        assert_eq!(interlaced.vi_field(), 0);
        assert_eq!(interlaced.vi_current() & 1, 0);
        interlaced
            .advance_to(at(1_000), &mut rdram)
            .unwrap();
        assert_eq!(interlaced.vi_field(), 1);
        assert_eq!(interlaced.vi_current(), 1);
        interlaced
            .advance_to(at(1_999), &mut rdram)
            .unwrap();
        assert_eq!(interlaced.vi_field(), 1);
        assert_eq!(interlaced.vi_current() & 1, 1);
        interlaced
            .advance_to(at(2_000), &mut rdram)
            .unwrap();
        assert_eq!(interlaced.vi_field(), 0);
        assert_eq!(interlaced.vi_current(), 0);
    }


    #[test]
    fn vi_raw_register_file_masks_documented_fields_and_reschedules_interrupt() {
        let mut fabric = fabric();
        fabric.write_mmio(VI_STATUS_REG, 0xFFFF_FFFF).unwrap();
        fabric.write_mmio(VI_ORIGIN_REG, 0xFFFF_FFFF).unwrap();
        fabric.write_mmio(VI_V_SYNC_REG, 0xFFFF_FFFF).unwrap();
        fabric.write_mmio(VI_INTR_REG, 0xFFFF_FFFF).unwrap();
        assert_eq!(fabric.read_mmio(VI_STATUS_REG).unwrap(), 0x1FFFF);
        assert_eq!(fabric.read_mmio(VI_ORIGIN_REG).unwrap(), 0x00FF_FFFF);
        assert_eq!(fabric.read_mmio(VI_V_SYNC_REG).unwrap(), 0x3FF);
        assert_eq!(fabric.read_mmio(VI_INTR_REG).unwrap(), 0x3FF);

        fabric.arm_vi(Cycles::new(1_000)).unwrap();
        let old_deadline = fabric.next_deadline().unwrap();
        fabric.write_mmio(VI_INTR_REG, 2).unwrap();
        let new_deadline = fabric.next_deadline().unwrap();
        assert!(new_deadline < old_deadline);
        assert_eq!(new_deadline, at(2));
    }

    // Seed the four DPC counters to distinct nonzero values (1,2,3,4) with the
    // renderer idle so counter-clear behavior can be observed in isolation.

    #[test]
    fn dpc_status_counter_clear_commands_are_selective() {
        let cases = [
            (DPC_STATUS_CLEAR_CLOCK_COUNTER_COMMAND, (0, 2, 3, 4)),
            (DPC_STATUS_CLEAR_CMD_COUNTER_COMMAND, (1, 0, 3, 4)),
            (DPC_STATUS_CLEAR_PIPE_COUNTER_COMMAND, (1, 2, 0, 4)),
            (DPC_STATUS_CLEAR_TMEM_COUNTER_COMMAND, (1, 2, 3, 0)),
        ];
        for (command, (clock, busy, pipe, tmem)) in cases {
            let mut fabric = fabric();
            seed_dpc_counters(&mut fabric);
            let status_before = fabric.read_mmio(DPC_STATUS_REG).unwrap();
            fabric.write_mmio(DPC_STATUS_REG, command).unwrap();
            let s = fabric.snapshot();
            assert_eq!(
                (s.dpc_clock, s.dpc_busy, s.dpc_pipe_busy, s.dpc_tmem_busy),
                (clock, busy, pipe, tmem),
                "command {command:#06x} cleared the wrong counter(s)"
            );
            assert_eq!(
                fabric.read_mmio(DPC_STATUS_REG).unwrap(),
                status_before,
                "a counter-clear command must not perturb STATUS mode bits"
            );
        }
    }


    #[test]
    fn dpc_counter_clears_during_renderer_admission_survive_cancellation() {
        let mut fabric = fabric();
        seed_dpc_counters(&mut fabric);
        let before = fabric.snapshot();

        let submission = fabric
            .request_dpc_submission(DpcSubmissionSource::Rdram, 0x100, 0x180)
            .unwrap()
            .expect("unfrozen DPC submission must publish");
        // Clear all four counters while the renderer submission is pending.
        let clear_all = DPC_STATUS_CLEAR_CLOCK_COUNTER_COMMAND
            | DPC_STATUS_CLEAR_CMD_COUNTER_COMMAND
            | DPC_STATUS_CLEAR_PIPE_COUNTER_COMMAND
            | DPC_STATUS_CLEAR_TMEM_COUNTER_COMMAND;
        fabric.write_mmio(DPC_STATUS_REG, clear_all).unwrap();
        fabric.cancel_dpc_submission(submission.token).unwrap();

        let after = fabric.snapshot();
        // Admission is reversed...
        assert_eq!(after.dpc_start, before.dpc_start);
        assert_eq!(after.dpc_end, before.dpc_end);
        assert_eq!(after.dpc_current, before.dpc_current);
        assert_eq!(after.dpc_status, before.dpc_status);
        // ...but the cleared counters are NOT resurrected by the rollback.
        assert_eq!(
            (
                after.dpc_clock,
                after.dpc_busy,
                after.dpc_pipe_busy,
                after.dpc_tmem_busy
            ),
            (0, 0, 0, 0),
            "cancellation must not resurrect counters cleared during admission"
        );
    }


    #[test]
    fn dpc_status_mode_commands_during_renderer_admission_survive_cancellation() {
        // (initial command, interleaved command, control mask, expected control after)
        let cases = [
            (
                0x01,
                0x02,
                DPC_STATUS_XBUS_DMEM_DMA,
                DPC_STATUS_XBUS_DMEM_DMA,
            ),
            (0x02, 0x01, DPC_STATUS_XBUS_DMEM_DMA, 0),
            (0x04, 0x08, DPC_STATUS_FREEZE, DPC_STATUS_FREEZE),
            (0x10, 0x20, DPC_STATUS_FLUSH, DPC_STATUS_FLUSH),
            (0x10, 0x10, DPC_STATUS_FLUSH, 0),
        ];
        for (initial, interleaved, control_mask, expected_control) in cases {
            let mut fabric = fabric();
            fabric.write_mmio(DPC_STATUS_REG, initial).unwrap();
            let before = fabric.snapshot();

            let submission = fabric
                .request_dpc_submission(DpcSubmissionSource::Dmem, 0x100, 0x180)
                .unwrap()
                .expect("unfrozen DPC submission must publish");
            if interleaved == 0x10 { fabric.write_mmio(DPC_STATUS_REG, 0x20).unwrap(); }
            fabric.write_mmio(DPC_STATUS_REG, interleaved).unwrap();
            fabric.cancel_dpc_submission(submission.token).unwrap();

            let after = fabric.snapshot();
            assert_eq!(after.dpc_start, before.dpc_start);
            assert_eq!(after.dpc_end, before.dpc_end);
            assert_eq!(after.dpc_current, before.dpc_current);
            assert_eq!(
                after.dpc_status & control_mask,
                expected_control,
                "interleaved mode command {interleaved:#04x} did not survive cancellation"
            );
            assert_eq!(
                after.dpc_status & !control_mask,
                before.dpc_status & !control_mask,
                "cancellation moved a status bit outside the interleaved command's mask"
            );
        }
    }


    #[test]
    fn raw_sp_status_clear_halt_requests_an_rsp_start_on_the_halted_edge() {
        // Hardware starts the RSP when a STATUS write clears HALT on a halted
        // unit. The device models registers, not execution, so it reports the
        // edge as an effect for a host to act on -- rather than latching the
        // bit and leaving a guest that kicked the RSP through raw MMIO waiting
        // forever on an SP interrupt nothing will raise.
        let mut fabric = fabric();
        fabric.write_mmio(SP_PC_REG, 0x0A8).unwrap();

        // Resets halted, so the first clear-halt is the starting edge.
        assert_eq!(
            fabric.write_mmio(SP_STATUS_REG, 1 << 0).unwrap(),
            DeviceMmioWriteEffect::RspStartRequested { pc: 0x0A8 }
        );

        // Already running: a repeated clear-halt must NOT re-enter a live task.
        assert_eq!(
            fabric.write_mmio(SP_STATUS_REG, 1 << 0).unwrap(),
            DeviceMmioWriteEffect::None
        );

        // Halting and clearing again is a fresh edge.
        assert_eq!(
            fabric.write_mmio(SP_STATUS_REG, 1 << 1).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(
            fabric.write_mmio(SP_STATUS_REG, 1 << 0).unwrap(),
            DeviceMmioWriteEffect::RspStartRequested { pc: 0x0A8 }
        );
    }


    #[test]
    fn sp_status_writes_that_do_not_release_halt_request_no_start() {
        // Only the halt bit gates execution. Signal/interrupt/single-step
        // commands must not be mistaken for a kick.
        let mut fabric = fabric();
        for command in [1 << 2, 1 << 4, SP_SET_YIELD, SP_SET_YIELDED, 1 << 6] {
            assert_eq!(
                fabric.write_mmio(SP_STATUS_REG, command).unwrap(),
                DeviceMmioWriteEffect::None,
                "command {command:#x} released halt"
            );
        }
    }

#[test]
fn vi_beam_stays_stopped_while_vi_ctrl_type_is_zero() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(0);
    fabric.configure_tv_type(TvType::Ntsc).unwrap();
    fabric.write_mmio(VI_STATUS_REG, 0x40).unwrap();
    fabric.write_mmio(VI_V_SYNC_REG, 525).unwrap();
    fabric.write_mmio(VI_H_SYNC_REG, 3_093).unwrap();
    fabric.write_mmio(VI_INTR_REG, 2).unwrap();
    fabric.advance_to(at(5_000_000), &mut rdram).unwrap();
    assert_eq!(fabric.read_mmio(VI_CURRENT_REG).unwrap(), 0);
    assert_eq!(fabric.next_vi_deadline(), None);
    assert!(!fabric.interrupt_pending(InterruptSource::Vi));

    fabric.write_mmio(VI_STATUS_REG, 2).unwrap();
    assert_eq!(fabric.vi_current(), 0);
    let first = fabric.next_vi_deadline().unwrap();
    fabric.advance_to(first, &mut rdram).unwrap();
    assert!(fabric.interrupt_pending(InterruptSource::Vi));
    let running = (fabric.vi_current(), fabric.next_vi_deadline());
    fabric.write_mmio(VI_STATUS_REG, 3).unwrap();
    assert_eq!((fabric.vi_current(), fabric.next_vi_deadline()), running);
    fabric.write_mmio(VI_STATUS_REG, 0).unwrap();
    assert_eq!(fabric.vi_current(), 0);
    assert_eq!(fabric.next_vi_deadline(), None);
    assert!(fabric.interrupt_pending(InterruptSource::Vi));
    fabric.write_mmio(VI_CURRENT_REG, 0).unwrap();
    fabric.advance_to(at(9_000_000), &mut rdram).unwrap();
    assert!(!fabric.interrupt_pending(InterruptSource::Vi));
    fabric.write_mmio(VI_STATUS_REG, 3).unwrap();
    assert_eq!(fabric.vi_current(), 0);
    assert_eq!(fabric.next_vi_deadline().unwrap().get(), first.get() + 4_000_000);
}

#[test]
fn boot_vi_registration_before_queue_creation_window() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(0);
    fabric.configure_tv_type(TvType::Ntsc).unwrap();
    fabric.write_mmio(VI_V_SYNC_REG, 525).unwrap();
    fabric.write_mmio(VI_H_SYNC_REG, 3_093).unwrap();
    // The handler is registered before its queue exists. Half-line 2 would
    // fire inside the 18k-cycle gap if sync writes started the beam.
    fabric.write_mmio(VI_INTR_REG, 2).unwrap();
    fabric.advance_to(at(18_000), &mut rdram).unwrap();
    assert!(!fabric.interrupt_pending(InterruptSource::Vi));
    fabric.write_mmio(VI_STATUS_REG, 2).unwrap();
    let first = fabric.next_vi_deadline().unwrap();
    assert!(first.get() > 18_000 && first.get() < 36_000);
    fabric.advance_to(first, &mut rdram).unwrap();
    assert!(fabric.interrupt_pending(InterruptSource::Vi));
}

#[test]
fn hw1_mi_conflicting_pairs_preserve_each_mask_bit() {
    let mut f = fabric();
    for mask in 0..64 {
        let commands = (0..6).fold(0, |v, i| v | ((1 + ((mask >> i) & 1)) << (2 * i)));
        f.write_mmio(MI_INTR_MASK_REG, commands).unwrap();
        f.write_mmio(MI_INTR_MASK_REG, 0xfff).unwrap();
        assert_eq!(f.read_mmio(MI_INTR_MASK_REG).unwrap(), mask);
    }
}

#[test]
fn hw1_pi_lengths_ignore_reserved_bits_and_read_back() {
    for reg in [PI_WR_LEN_REG, PI_RD_LEN_REG] {
        let mut f = fabric();
        let cart = if reg == PI_RD_LEN_REG {
            0x0800_0000
        } else {
            0x1000_0000
        };
        f.write_mmio(PI_CART_ADDR_REG, cart).unwrap();
        f.write_mmio(reg, 0xff00_0007).unwrap();
        assert_eq!(f.evidence_snapshot().pending_pi.unwrap().request.len, 8);
        assert_eq!(f.read_mmio(reg).unwrap(), 0x7f);
    }
}

#[test]
fn hw1_flush_discards_frozen_and_new_ranges() {
    let mut f = fabric();
    f.write_mmio(DPC_STATUS_REG, 1 << 3).unwrap();
    f.write_mmio(DPC_START_REG, 8).unwrap();
    f.write_mmio(DPC_END_REG, 16).unwrap();
    assert_eq!(f.write_mmio(DPC_STATUS_REG, (1 << 5) | (1 << 2)).unwrap(), DeviceMmioWriteEffect::None);
    assert_eq!(f.write_mmio(DPC_END_REG, 24).unwrap(), DeviceMmioWriteEffect::None);
    f.write_mmio(DPC_STATUS_REG, 1 << 4).unwrap();
    let DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } =
        f.write_mmio(DPC_END_REG, 32).unwrap() else { panic!("fresh END did not fetch") };
    assert_eq!((submission.start, submission.end), (24, 32));
}

#[test]
fn hw1_direct_word_owns_si_through_restore() {
    use crate::state_codec::{decode_state, encode_state};
    let mut f = fabric();

    f.pif_ram_cpu_write_w(0, 0x1234_5678).unwrap();
    assert_eq!(f.si_status() & 3, 3);
    let mut loaded = fabric();
    loaded.load_state(decode_state(&encode_state(&f.save_state())).unwrap());
    let end = f.next_deadline().unwrap().get();
    for t in [end - 1, end] {
        let mut ram = Rdram::new(0);
        assert_eq!(f.advance_to(at(t), &mut ram).unwrap(), loaded.advance_to(at(t), &mut ram).unwrap());
        assert_eq!(f.evidence_snapshot(), loaded.evidence_snapshot());
        assert_eq!(f.interrupt_pending(InterruptSource::Si), t == end);
        assert_eq!(f.pif_ram_cpu_read_w(0), 0x1234_5678);
    }
}

#[test]
fn hw1_restore_preserves_break_policy_and_samples_live_status() {
    use crate::state_codec::{decode_state, encode_state};
    for plan in [RcpTaskCompletionPlan::BreakOnly, RcpTaskCompletionPlan::SpOnly] {
        for enabled in [false, true] {
            let mut f = fabric();
            f.start_rcp_task(plan).unwrap();
            let mut loaded = fabric();
            loaded.load_state(decode_state(&encode_state(&f.save_state())).unwrap());
            let mut ram = Rdram::new(0);
            for device in [&mut f, &mut loaded] {
                device.write_sp_status(if enabled { 1 << 8 } else { 1 << 7 });
                let events = device.advance_to(at(1), &mut ram).unwrap();
                let interrupt = enabled || plan == RcpTaskCompletionPlan::SpOnly;
                assert_eq!(device.interrupt_pending(InterruptSource::Sp), interrupt);
                assert_eq!(events.len(), usize::from(interrupt));
            }
            assert_eq!(f.evidence_snapshot(), loaded.evidence_snapshot());
        }
    }
}

#[test]
fn hw1_sp_dma_peak_clock_and_restore() {
    use crate::state_codec::{decode_state, encode_state};
    for (bytes, ticks) in [(8, 14), (16, 15), (512, 108), (2048, 396), (4096, 780)] {
        let mut f = fabric();
        f.write_mmio(SP_RD_LEN_REG, bytes - 1).unwrap();
        assert_eq!(f.next_deadline(), Some(at(ticks)));
        let mut loaded = fabric();
        loaded.load_state(decode_state(&encode_state(&f.save_state())).unwrap());
        for t in [ticks - 1, ticks] {
            for device in [&mut f, &mut loaded] {
                device.advance_to(at(t), &mut Rdram::new(4096)).unwrap();
                assert_eq!(device.read_mmio(SP_DMA_BUSY_REG).unwrap(), u32::from(t < ticks));
            }
            assert_eq!(f.evidence_snapshot(), loaded.evidence_snapshot());
        }
    }
}

#[test]
fn hw1_flush_during_admission_prevents_late_tail_replay() {
    for clear_before_park in [false, true] {
        let mut f = fabric();
        f.write_mmio(DPC_START_REG, 8).unwrap();
        let DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } =
            f.write_mmio(DPC_END_REG, 16).unwrap() else { panic!("expected admission") };
        f.write_mmio(DPC_STATUS_REG, 1 << 5).unwrap();
        if clear_before_park {
            f.write_mmio(DPC_STATUS_REG, 1 << 4).unwrap();
        }
        f.park_dpc_submission(submission.token, 8, 16, 32, vec![0x0800_0000, 0]).unwrap();
        if !clear_before_park {
            f.write_mmio(DPC_STATUS_REG, 1 << 4).unwrap();
        }
        assert_eq!(f.read_mmio(DPC_CURRENT_REG).unwrap(), 16);
        let DeviceMmioWriteEffect::DpcSubmissionRequested { submission, retained_tail } =
            f.write_mmio(DPC_END_REG, 40).unwrap() else { panic!("expected fresh range") };
        assert_eq!((submission.start, submission.end), (16, 40));
        assert!(retained_tail.is_empty());
    }
}

#[test]
fn hw2b_vi_comparator() {
    for (total, target, samples) in [
        (525, 14, [14, 14]),
        (525, 15, [14, 14]),
        (524, 14, [14, 13]),
        (524, 15, [14, 15]),
    ] {
        let mut f = fabric();
        let mut ram = Rdram::new(0);
        f.write_mmio(VI_V_SYNC_REG, total).unwrap();
        f.write_mmio(VI_INTR_REG, target).unwrap();
        f.arm_vi(Cycles::new(10000)).unwrap();
        for sample in samples {
            f.advance_to(f.next_vi_deadline().unwrap(), &mut ram)
                .unwrap();
            assert_eq!(f.vi_current(), sample);
            f.write_mmio(VI_CURRENT_REG, 0).unwrap();
        }
        f.write_mmio(VI_INTR_REG, 1023).unwrap();
        assert_eq!(f.next_vi_deadline(), None);
        f.advance_to(at(50000), &mut ram).unwrap();
        assert!(!f.interrupt_pending(InterruptSource::Vi));
        f.write_mmio(VI_INTR_REG, 0).unwrap();
        assert!(f.next_vi_deadline().is_some());
    }
}

#[test]
fn hw2b_pi_max_and_crossing() {
    for reg in [PI_RD_LEN_REG, PI_WR_LEN_REG] {
        for (cart, dram, len) in [
            (0x0800_0000, 0, u32::MAX),
            (0x0800_0000, 0x7ffffe, 7),
            (0x0fff_fffe, 0, 7),
        ] {
            let mut f = fabric();
            f.write_mmio(PI_CART_ADDR_REG, cart).unwrap();
            f.write_mmio(PI_DRAM_ADDR_REG, dram).unwrap();
            f.write_mmio(reg, len).unwrap();
            assert_eq!(f.read_mmio(PI_STATUS_REG).unwrap() & 5, 4);
            assert!(f.evidence_snapshot().pending_pi.is_none());
            f.write_mmio(PI_STATUS_REG, 1).unwrap();
            assert_eq!(f.read_mmio(PI_STATUS_REG).unwrap() & 5, 0);
        }
    }
}

#[test]
fn hw2b_ai_clock_and_mirrors() {
    for gate in [AI_BITRATE_REG, AI_CONTROL_REG] {
        let mut f = fabric();
        let mut ram = Rdram::new(0);
        f.configure_tv_type(TvType::Ntsc).unwrap();
        f.write_mmio(AI_DACRATE_REG, 1000).unwrap();
        f.write_mmio(AI_BITRATE_REG, 15).unwrap();
        f.write_mmio(AI_CONTROL_REG, 1).unwrap();
        f.write_mmio(AI_LEN_REG, 128).unwrap();
        f.write_mmio(AI_LEN_REG, 64).unwrap();
        assert_eq!(f.ai_status() & 1, 1);
        f.advance_to(at(20000), &mut ram).unwrap();
        let remaining = f.ai_length();
        assert!((1..128).contains(&remaining));
        f.write_mmio(gate, 0).unwrap();
        use crate::state_codec::{decode_state, encode_state};
        let mut restored = fabric();
        restored.load_state(decode_state(&encode_state(&f.save_state())).unwrap());
        f.advance_to(at(100000), &mut ram).unwrap();
        restored.advance_to(at(100000), &mut ram).unwrap();
        assert_eq!(f.evidence_snapshot(), restored.evidence_snapshot());
        for reg in [
            AI_LEN_REG,
            AI_CONTROL_REG,
            AI_DRAM_ADDR_REG,
            AI_DACRATE_REG,
            AI_BITRATE_REG,
        ] {
            assert_eq!(f.read_mmio(reg).unwrap(), remaining);
        }
        assert!(!f.interrupt_pending(InterruptSource::Ai));
        f.write_mmio(gate, 1).unwrap();
        restored.write_mmio(gate, 1).unwrap();
        assert_eq!(f.next_deadline(), restored.next_deadline());
        f.advance_to(at(200000), &mut ram).unwrap();
        restored.advance_to(at(200000), &mut ram).unwrap();
        assert_eq!(f.evidence_snapshot(), restored.evidence_snapshot());
        assert_eq!(f.ai_length(), 0);
        assert_eq!(f.ai_status() & 1, 0);
        assert!(f.interrupt_pending(InterruptSource::Ai));
    }
}

#[test]
fn hw2b_interlaced_zero_and_terminal_line() {
    let mut f = fabric();
    let mut ram = Rdram::new(0);
    f.write_mmio(VI_V_SYNC_REG, 524).unwrap();
    f.write_mmio(VI_INTR_REG, 0).unwrap();
    f.arm_vi(Cycles::new(26_300)).unwrap();
    for (deadline, current) in [(26_200, 524), (52_600, 0)] {
        assert_eq!(f.next_vi_deadline(), Some(at(deadline)));
        f.advance_to(at(deadline), &mut ram).unwrap();
        assert_eq!(f.vi_current(), current);
        f.write_mmio(VI_CURRENT_REG, 0).unwrap();
    }
    f.write_mmio(VI_INTR_REG, 525).unwrap();
    assert_eq!(f.next_vi_deadline(), None);
    f.write_mmio(VI_INTR_REG, 524).unwrap();
    assert_eq!(f.next_vi_deadline(), Some(at(78_800)));
}

#[test]
fn hw2b_stopped_ai_clock_defers_first_tick() {
    for len in [0, 128] {
        let mut f = fabric();
        let mut ram = Rdram::new(0);
        f.configure_tv_type(TvType::Ntsc).unwrap();
        f.write_mmio(AI_BITRATE_REG, 0).unwrap();
        f.write_mmio(AI_CONTROL_REG, 1).unwrap();
        f.write_mmio(AI_LEN_REG, len).unwrap();
        f.advance_to(at(1000), &mut ram).unwrap();
        assert_ne!(f.ai_status() & AI_STATUS_BUSY, 0);
        assert_eq!(f.ai_length(), len);
        let effect = f.write_mmio(AI_BITRATE_REG, 15).unwrap();
        assert_eq!(
            matches!(effect, DeviceMmioWriteEffect::AiDmaStarted(_)),
            len != 0
        );
        f.advance_to(at(2000), &mut ram).unwrap();
        assert_eq!(f.ai_status() & AI_STATUS_BUSY, 0);
    }
}

#[test]
fn hw2b_pi_oversized_sram_never_owns_a_completion() {
    let mut f = fabric();
    let part = crate::save::SaveType::SramBanked;
    f.pi_dma_mut()
        .set_save(Box::new(crate::save::InMemorySaveStorage::for_device(part)));
    f.write_mmio(PI_CART_ADDR_REG, 0x0800_0000).unwrap();
    for reg in [PI_RD_LEN_REG, PI_WR_LEN_REG] {
        f.write_mmio(reg, part.byte_len() as u32).unwrap();
        assert_eq!(f.pi_status_word(), PI_STATUS_ERROR);
        assert!(f.pending_pi_request().is_none());
        f.write_mmio(PI_STATUS_REG, 1).unwrap();
    }
    f.write_mmio(PI_WR_LEN_REG, part.byte_len() as u32 - 1)
        .unwrap();
    assert_eq!(f.pi_status_word(), PI_STATUS_DMA_BUSY);
}

#[test]
fn hw2c_si_installed_prefix_and_unpopulated_tail() {
    let mut f = fabric();
    f.set_si_latency(Cycles::new(5));
    let mut ram = Rdram::new(0x800000);
    ram.dma_write_bytes(0x7fffe0, &[0x55; 32]);
    ram.dma_write_bytes(0, &[0xaa; 64]);
    for (addr, count) in [(0x7fffe0, 32), (0x4c8000c1, 0)] {
        f.write_mmio(SI_DRAM_ADDR_REG, addr).unwrap();
        f.write_mmio(SI_PIF_ADDR_WR64B_REG, 0).unwrap();
        f.advance_to(f.next_deadline().unwrap(), &mut ram).unwrap();
        assert_eq!(&f.pif_ram()[..count], &vec![0x55; count]);
        assert_eq!(&f.pif_ram()[count..], &vec![0; 64 - count]);
        ram.dma_write_bytes(0x7fffe0, &[0xbb; 32]);
        f.write_mmio(SI_STATUS_REG, 0).unwrap();
        f.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
        f.advance_to(f.next_deadline().unwrap(), &mut ram).unwrap();
        assert_eq!(f.si_status(), 1 << 12);
        assert_eq!(
            ram.dma_read_bytes_flat(0x7fffe0, 32),
            [if count == 0 { 0xbb } else { 0x55 }; 32]
        );
        assert_eq!(ram.dma_read_bytes_flat(0, 64), [0xaa; 64]);
    }
}

#[test]
fn hw2c_mask_commands_keep_low_bits() {
    let mut f = fabric();
    f.write_mmio(MI_INTR_MASK_REG, 0x1000_0002).unwrap();
    assert_eq!(f.read_mmio(MI_INTR_MASK_REG).unwrap(), 1);
    f.raise_interrupt(InterruptSource::Pi);
    f.write_mmio(PI_STATUS_REG, 0xeb1d_2802).unwrap();
    assert!(!f.interrupt_pending(InterruptSource::Pi));
}

#[test]
fn hw2c_fabric_si_excludes_host_backing_in_both_directions() {
    let mut f = fabric();
    f.set_si_latency(Cycles::new(5));
    let edge = crate::rdram::DEFAULT_RDRAM_SIZE;
    let mut ram = Rdram::new(edge + 64);
    ram.dma_write_bytes(edge - 32, &[0x55; 32]);
    ram.dma_write_bytes(edge, &[0xa0; 64]);
    f.write_mmio(SI_DRAM_ADDR_REG, (edge - 32) as u32).unwrap();
    f.write_mmio(SI_PIF_ADDR_WR64B_REG, 0).unwrap();
    f.advance_to(at(5), &mut ram).unwrap();
    assert_eq!(&f.pif_ram()[..32], &[0x55; 32]);
    assert_eq!(&f.pif_ram()[32..], &[0; 32]);

    ram.dma_write_bytes(edge - 32, &[0; 32]);
    f.write_mmio(SI_STATUS_REG, 0).unwrap();
    f.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
    f.advance_to(at(10), &mut ram).unwrap();
    assert_eq!(ram.dma_read_bytes_flat(edge - 32, 32), [0x55; 32]);
    assert_eq!(ram.dma_read_bytes_flat(edge, 64), [0xa0; 64]);
    assert_eq!(f.si_status(), 1 << 12);
}

#[test]
fn hw3a_dpc_readonly_register_writes_do_not_fault_or_mutate_counters() {
    let mut f = fabric();
    f.advance_clock_if_idle(at(300));
    let before = [
        f.read_mmio(DPC_CURRENT_REG).unwrap(),
        f.read_mmio(DPC_CLOCK_REG).unwrap(),
        f.read_mmio(DPC_BUFBUSY_REG).unwrap(),
        f.read_mmio(DPC_PIPEBUSY_REG).unwrap(),
        f.read_mmio(DPC_TMEM_REG).unwrap(),
    ];
    for reg in [
        DPC_CURRENT_REG,
        DPC_CLOCK_REG,
        DPC_BUFBUSY_REG,
        DPC_PIPEBUSY_REG,
        DPC_TMEM_REG,
    ] {
        assert_eq!(
            f.write_mmio(reg, 0x00CB_E9EB).unwrap(),
            DeviceMmioWriteEffect::None
        );
    }
    let after = [
        f.read_mmio(DPC_CURRENT_REG).unwrap(),
        f.read_mmio(DPC_CLOCK_REG).unwrap(),
        f.read_mmio(DPC_BUFBUSY_REG).unwrap(),
        f.read_mmio(DPC_PIPEBUSY_REG).unwrap(),
        f.read_mmio(DPC_TMEM_REG).unwrap(),
    ];
    assert_eq!(after, before);
}

#[test]
fn hw3a_pi_status_writes_ignore_unused_upper_bits() {
    let mut f = fabric();
    let mut rdram = Rdram::new(0x1000);
    f.write_mmio(PI_DRAM_ADDR_REG, 0).unwrap();
    f.write_mmio(PI_CART_ADDR_REG, 0x1000_0000).unwrap();
    f.write_mmio(PI_WR_LEN_REG, 63).unwrap();
    assert_eq!(f.read_mmio(PI_STATUS_REG).unwrap(), PI_STATUS_DMA_BUSY);

    // Unused upper bits [31:2] with command bits [1:0] == 00 are a no-op.
    assert_eq!(
        f.write_mmio(PI_STATUS_REG, 0xFFFF_FFFC).unwrap(),
        DeviceMmioWriteEffect::None
    );
    assert_eq!(f.read_mmio(PI_STATUS_REG).unwrap(), PI_STATUS_DMA_BUSY);

    // Finish the DMA to latch PI_STATUS_INTERRUPT, then clear it with upper bits set.
    let deadline = f.next_deadline().unwrap();
    f.advance_to(deadline, &mut rdram).unwrap();
    assert_eq!(f.read_mmio(PI_STATUS_REG).unwrap(), PI_STATUS_INTERRUPT);
    f.write_mmio(PI_STATUS_REG, 0xFFFF_FFFC).unwrap();
    assert_eq!(f.read_mmio(PI_STATUS_REG).unwrap(), PI_STATUS_INTERRUPT);
    f.write_mmio(PI_STATUS_REG, 0xFFFF_FFFE).unwrap();
    assert_eq!(f.read_mmio(PI_STATUS_REG).unwrap(), 0);

    // Start another DMA and reset/abort it with bit 0 + upper bits set.
    f.write_mmio(PI_WR_LEN_REG, 63).unwrap();
    assert_eq!(f.read_mmio(PI_STATUS_REG).unwrap(), PI_STATUS_DMA_BUSY);
    f.write_mmio(PI_STATUS_REG, 0xFFFF_FFFD).unwrap();
    assert_eq!(f.read_mmio(PI_STATUS_REG).unwrap(), 0);
    assert!(f.pending_pi_request().is_none());
}

#[test]
fn hw3a_pif_dma_latch_admits_terminate_boot_bit_0x08_and_clears_it() {
    let mut latch = PifDmaLatch::default();
    let mut pif_ram = [0u8; 64];
    let mut frame = [0u8; 64];

    // 0x09 = Joybus configure (0x01) | TerminateBoot (0x08).
    frame[63] = 0x09;
    latch.store(&mut pif_ram, &frame, Cycles::ZERO).unwrap();
    assert_eq!(pif_ram[63], 0);
    assert!(latch.runs_pif(SiDmaKind::PifToDram, &pif_ram));

    // 0x08 alone preserves configured joybus state and clears bit 0x08.
    frame[63] = 0x08;
    latch.store(&mut pif_ram, &frame, Cycles::ZERO).unwrap();
    assert_eq!(pif_ram[63], 0);
    assert!(latch.runs_pif(SiDmaKind::PifToDram, &pif_ram));

    // 0x0A = CIC challenge (0x02) | TerminateBoot (0x08) clears 0x08 and keeps 0x02.
    frame[63] = 0x0A;
    latch.store(&mut pif_ram, &frame, Cycles::ZERO).unwrap();
    assert_eq!(pif_ram[63], 0x02);
    assert!(latch.runs_pif(SiDmaKind::PifToDram, &pif_ram));

    // Reserved/boot bits are masked cleanly per HW-2c (ambiguity §68).
    for masked in [0x10u8, 0x20, 0x40, 0x04, 0x80] {
        frame[63] = masked;
        latch.store(&mut pif_ram, &frame, Cycles::ZERO).unwrap();
        assert_eq!(pif_ram[63], 0);
    }
}
