use super::*;

const CONTROL_CYCLES: u64 = crate::device::si_timing::PIF_WORD_WRITE_CYCLES.get();
const BASE_DMA_CYCLES: u64 = crate::device::si_timing::SI_DMA_BASE_CYCLES.get();
const DMA: SiDmaRequest = SiDmaRequest {
    kind: SiDmaKind::PifToDram,
    dram_addr: RdramAddr::from_offset(0),
};

fn control(at: crate::EmulatedInstant, event_sequence: u64) -> InterruptOccurrence {
    InterruptOccurrence {
        source: InterruptSource::Si,
        at,
        event_sequence,
    }
}

fn completion(interrupt: InterruptOccurrence) -> DeviceNotification {
    DeviceNotification::PifControlComplete {
        command: PifControlCommand::TerminateBoot,
        interrupt,
    }
}

#[test]
fn pending_si_level_coalesces_direct_pif_completion_and_clears_via_si_status() {
    let prior_direct = control(at(CONTROL_CYCLES), 0);
    for (first_tick, first, expected_occurrence) in [
        (BASE_DMA_CYCLES, DeviceNotification::SiDmaComplete(DMA), None),
        (CONTROL_CYCLES, completion(prior_direct), Some(prior_direct)),
    ] {
        let mut fabric = fabric();
        let mut rdram = Rdram::new(64);
        if matches!(first, DeviceNotification::SiDmaComplete(_)) {
            fabric.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
        } else {
            fabric.pif_ram_cpu_write_w(60, 8).unwrap();
        }
        assert_eq!(
            fabric.advance_to(at(first_tick), &mut rdram).unwrap(),
            [first]
        );
        assert_eq!(fabric.si_status(), 1 << 12);
        assert!(fabric.interrupt_pending(InterruptSource::Si));
        assert_eq!(
            fabric.pending_interrupt_occurrence(InterruptSource::Si),
            expected_occurrence
        );
        assert!(!fabric.cpu_interrupt_pending());

        fabric.pif_ram_cpu_write_w(60, 8).unwrap();
        assert_eq!(fabric.pif_ram_cpu_read_w(60), 8);
        assert_eq!(fabric.si_status(), (1 << 12) | 3);
        let deadline = first_tick + CONTROL_CYCLES;
        assert!(fabric
            .advance_to(at(deadline - 1), &mut rdram)
            .unwrap()
            .is_empty());
        assert_eq!(fabric.pif_ram_cpu_read_w(60), 8);
        assert_eq!(fabric.si_status(), (1 << 12) | 3);

        assert!(fabric
            .advance_to(at(deadline), &mut rdram)
            .unwrap()
            .is_empty());
        assert_eq!(fabric.pif_ram_cpu_read_w(60), 0);
        assert_eq!(fabric.si_status(), 1 << 12);
        assert!(fabric.interrupt_pending(InterruptSource::Si));
        assert_eq!(
            fabric.pending_interrupt_occurrence(InterruptSource::Si),
            expected_occurrence
        );
        assert_eq!(fabric.next_deadline(), None);
        assert_eq!(
            fabric
                .trace()
                .iter()
                .filter(|e| e.kind == DeviceTraceKind::MiInterruptRaised(InterruptSource::Si))
                .count(),
            1
        );

        assert_eq!(
            fabric.write_mmio(SI_STATUS_REG, 0).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(fabric.si_status(), 0);
        assert!(!fabric.interrupt_pending(InterruptSource::Si));
        assert_eq!(
            fabric.pending_interrupt_occurrence(InterruptSource::Si),
            None
        );

        fabric.pif_ram_cpu_write_w(60, 8).unwrap();
        let next_deadline = at(deadline + CONTROL_CYCLES);
        let fresh_occurrence = control(next_deadline, 2);
        assert_eq!(
            fabric.advance_to(next_deadline, &mut rdram).unwrap(),
            [completion(fresh_occurrence)]
        );
        assert_eq!(
            fabric.pending_interrupt_occurrence(InterruptSource::Si),
            Some(fresh_occurrence)
        );
    }
}

#[test]
fn coalesced_direct_pif_completion_preserves_prior_host_occurrence_service() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    fabric.pif_ram_cpu_write_w(60, 8).unwrap();
    let first = control(at(CONTROL_CYCLES), 0);
    assert_eq!(
        fabric.advance_to(at(CONTROL_CYCLES), &mut rdram).unwrap(),
        [completion(first)]
    );

    fabric.pif_ram_cpu_write_w(60, 8).unwrap();
    let second_at = at(2 * CONTROL_CYCLES);
    assert!(fabric.advance_to(second_at, &mut rdram).unwrap().is_empty());

    fabric.set_interrupt_mask(InterruptSource::Si, true);
    assert!(fabric
        .prepare_host_interrupt_occurrence_service(control(second_at, 1))
        .is_none());
    let service = fabric
        .prepare_host_interrupt_occurrence_service(first)
        .unwrap();
    fabric.commit_host_interrupt_service(service);
    assert_eq!(fabric.si_status(), 0);
    assert!(!fabric.interrupt_pending(InterruptSource::Si));
    assert_eq!(
        fabric.pending_interrupt_occurrence(InterruptSource::Si),
        None
    );
}

#[test]
fn si_ack_during_direct_control_releases_only_the_previous_level() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    fabric.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
    assert_eq!(
        fabric.advance_to(at(BASE_DMA_CYCLES), &mut rdram).unwrap(),
        [DeviceNotification::SiDmaComplete(DMA)]
    );
    fabric.pif_ram_cpu_write_w(60, 8).unwrap();
    assert_eq!(fabric.si_status(), (1 << 12) | 3);
    assert!(fabric.advance_clock_if_idle(at(BASE_DMA_CYCLES + CONTROL_CYCLES - 1)));
    fabric.write_mmio(SI_STATUS_REG, u32::MAX).unwrap();
    assert_eq!(fabric.si_status(), 3);

    let deadline = at(BASE_DMA_CYCLES + CONTROL_CYCLES);
    let interrupt = control(deadline, 1);
    assert_eq!(
        fabric.advance_to(deadline, &mut rdram).unwrap(),
        [completion(interrupt)]
    );
    assert!(fabric.advance_to(deadline, &mut rdram).unwrap().is_empty());
    assert!(fabric
        .prepare_host_interrupt_occurrence_service(interrupt)
        .is_none());
    fabric.set_interrupt_mask(InterruptSource::Si, true);
    let service = fabric
        .prepare_host_interrupt_occurrence_service(interrupt)
        .unwrap();
    fabric.commit_host_interrupt_service(service);
    assert_eq!(fabric.si_status(), 0);
    assert!(fabric
        .prepare_host_interrupt_occurrence_service(interrupt)
        .is_none());
}

#[test]
fn si_dma_on_a_pending_direct_level_preserves_the_exact_service_and_heap_order() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    fabric.pif_ram_cpu_write_w(60, 8).unwrap();
    let interrupt = control(at(CONTROL_CYCLES), 0);
    assert_eq!(
        fabric.advance_to(at(CONTROL_CYCLES), &mut rdram).unwrap(),
        [completion(interrupt)]
    );
    fabric.set_si_latency(Cycles::new(1));
    fabric.start_dp_full_sync(Cycles::new(1)).unwrap();
    fabric.start_si_dma(DMA).unwrap();
    let deadline = at(CONTROL_CYCLES + 1);
    assert_eq!(
        fabric.advance_to(deadline, &mut rdram).unwrap(),
        [
            DeviceNotification::RcpTaskComplete(RcpTaskCompletion::Dp),
            DeviceNotification::SiDmaComplete(DMA),
        ]
    );
    assert_eq!(
        fabric
            .trace()
            .iter()
            .filter(|e| e.kind == DeviceTraceKind::MiInterruptRaised(InterruptSource::Si))
            .count(),
        1
    );
    fabric.set_interrupt_mask(InterruptSource::Si, true);
    let service = fabric
        .prepare_host_interrupt_occurrence_service(interrupt)
        .unwrap();
    fabric.commit_host_interrupt_service(service);
    assert_eq!(fabric.si_status(), 0);
    assert!(fabric.interrupt_pending(InterruptSource::Dp));
}

#[test]
fn direct_pif_write_completes_at_hardware_wr4b_latency_and_clears_on_si_status_ack() {
    assert_eq!(CONTROL_CYCLES, 3_225);
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    fabric.pif_ram_cpu_write_w(60, 8).unwrap();
    assert_eq!(fabric.next_deadline(), Some(at(3_225)));
    assert!(fabric.advance_to(at(3_224), &mut rdram).unwrap().is_empty());
    assert!(!fabric.interrupt_pending(InterruptSource::Si));
    assert_eq!(
        fabric.advance_to(at(3_225), &mut rdram).unwrap(),
        [completion(control(at(3_225), 0))]
    );
    assert!(fabric.interrupt_pending(InterruptSource::Si));
    assert_eq!(fabric.si_status(), 1 << 12);
    // Guest acknowledges before unmasking MI_INTR_SI, leaving no spurious IRQ.
    fabric.write_mmio(SI_STATUS_REG, 0).unwrap();
    fabric.set_interrupt_mask(InterruptSource::Si, true);
    assert!(!fabric.interrupt_pending(InterruptSource::Si));
    assert!(!fabric.cpu_interrupt_pending());
}
