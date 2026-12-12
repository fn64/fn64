use super::*;

const CONTROL_CYCLES: u64 = 4_616;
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
fn pending_si_level_traps_before_consuming_direct_pif_completion() {
    for (first_tick, first) in [
        (1, DeviceNotification::SiDmaComplete(DMA)),
        (CONTROL_CYCLES, completion(control(at(CONTROL_CYCLES), 0))),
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
        assert!(!fabric.cpu_interrupt_pending());

        fabric.pif_ram_cpu_write_w(60, 8).unwrap();
        let deadline = first_tick + CONTROL_CYCLES;
        assert!(fabric
            .advance_to(at(deadline - 1), &mut rdram)
            .unwrap()
            .is_empty());
        let before = fabric.evidence_snapshot();
        let trace_len = fabric.trace().len();
        let trap = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fabric.advance_to(at(deadline), &mut rdram)
        }))
        .expect_err("unacknowledged SI cannot accept an exact occurrence");
        assert!(trap
            .downcast_ref::<String>()
            .unwrap()
            .contains("arrived while its MI level remained pending"));
        assert_eq!(fabric.next_deadline(), Some(at(deadline)));
        assert_eq!(fabric.trace().len(), trace_len);
        assert_eq!(fabric.evidence_snapshot(), before);
    }
}

#[test]
fn si_ack_during_direct_control_releases_only_the_previous_level() {
    let mut fabric = fabric();
    let mut rdram = Rdram::new(64);
    fabric.write_mmio(SI_PIF_ADDR_RD64B_REG, 0).unwrap();
    assert_eq!(
        fabric.advance_to(at(1), &mut rdram).unwrap(),
        [DeviceNotification::SiDmaComplete(DMA)]
    );
    fabric.pif_ram_cpu_write_w(60, 8).unwrap();
    assert_eq!(fabric.si_status(), (1 << 12) | 3);
    assert!(fabric.advance_clock_if_idle(at(CONTROL_CYCLES)));
    fabric.write_mmio(SI_STATUS_REG, u32::MAX).unwrap();
    assert_eq!(fabric.si_status(), 3);

    let deadline = at(1 + CONTROL_CYCLES);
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
