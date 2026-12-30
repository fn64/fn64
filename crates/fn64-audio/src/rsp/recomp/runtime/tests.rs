use super::*;

#[test]
fn disabled_or_exhausted_dma_traces_do_not_build_the_payload() {
    let sequence = AtomicU64::new(0);
    let builds = std::cell::Cell::new(0);
    let build = || {
        builds.set(builds.get() + 1);
        7u8
    };

    assert_eq!(build_dma_trace(None, false, &sequence, build), None);
    assert_eq!(
        build_dma_trace(Some(DmaTraceConfig { limit: 0 }), false, &sequence, build),
        None
    );
    assert_eq!(
        build_dma_trace(Some(DmaTraceConfig { limit: 2 }), true, &sequence, build),
        None
    );
    assert_eq!(builds.get(), 0);

    assert_eq!(
        build_dma_trace(Some(DmaTraceConfig { limit: 2 }), false, &sequence, build),
        Some((1, 7))
    );
    assert_eq!(builds.get(), 1);
}

#[test]
fn disabled_dma_trace_does_not_parse_its_dependent_limit() {
    assert_eq!(parse_dma_trace_config(false, Some("invalid")), None);
    assert_eq!(
        parse_dma_trace_config(true, Some("13")),
        Some(DmaTraceConfig { limit: 13 })
    );
}

fn populate_distinct_architectural_state(machine: &mut RspMachine<'_>) {
    machine.ctx.r = core::array::from_fn(|index| 0x1000_0000 | index as u32);
    machine.ctx.dma_dram_address = 0x0102_0304;
    machine.ctx.dma_mem_address = 0x1112_1314;
    machine.ctx.dma_current_dram_address = 0x0506_0708;
    machine.ctx.dma_current_mem_address = 0x1516_1718;
    machine.ctx.dma_current_length = 0x2526_2728;
    machine.ctx.jump_target = 0x2122_2324;
    machine.ctx.resume_address = 0x3132_3334;
    machine.ctx.resume_delay = true;
    machine.ctx.rsp.regs.r[3][4] = -0x1234;
    machine.ctx.rsp.acc.set(5, -0x1234_5678);
    machine.ctx.rsp.flags.vco = 0x4567;
    machine.ctx.rsp.flags.vcc = 0x5678;
    machine.ctx.rsp.flags.vce = 0x69;
    machine.ctx.rsp.div_in = 0x6789;
    machine.ctx.rsp.div_in_loaded = true;
    machine.ctx.rsp.div_out = 0x789a;
    machine.ctx.steps = 0x8899_aabb_ccdd_eeff;
    machine.sp_status = 0x4142_4344;
    machine.sp_semaphore = true;
    machine.dma_read_length = 0x5152_5354;
    machine.dma_write_length = 0x6162_6364;
    machine.dp_start = 0x7172_7374;
    machine.dp_end = 0x8182_8384;
    machine.dp_current = 0x9192_9394;
    machine.dp_status = 0xa1a2_a3a4;
    machine.dp_clock = 0xb1b2_b3b4;
    machine.dp_busy = 0xc1c2_c3c4;
    machine.dp_pipe_busy = 0xd1d2_d3d4;
    machine.dp_tmem_busy = 0xe1e2_e3e4;
    machine.dp_submissions = vec![
        RspDpSubmission::from_xbus_bytes(
            0x100,
            0x108,
            vec![0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef],
        ),
        RspDpSubmission::from_rdram_words(0x200, 0x208, vec![0x89ab_cdef, 0x0123_4567]),
    ];
}

#[test]
fn architectural_snapshot_round_trips_every_future_visible_field() {
    let mut source_rdram = vec![0u8; 32];
    let mut source = RspMachine::new(&mut source_rdram);
    populate_distinct_architectural_state(&mut source);

    let state = source.snapshot_architectural_state();
    assert_eq!(state.gprs(), &source.ctx.r);
    assert_eq!(state.dma_dram_address(), 0x0102_0304);
    assert_eq!(state.dma_mem_address(), 0x1112_1314);
    assert_eq!(state.dma_current_dram_address(), 0x0506_0708);
    assert_eq!(state.dma_current_mem_address(), 0x1516_1718);
    assert_eq!(state.dma_current_length(), 0x2526_2728);
    assert_eq!(state.jump_target(), 0x2122_2324);
    assert_eq!(state.resume_address(), 0x3132_3334);
    assert!(state.resume_delay());
    assert_eq!(state.vu(), &source.ctx.rsp);
    assert_eq!(state.sp_status(), 0x4142_4344);
    assert!(state.sp_semaphore());
    assert_eq!(state.dma_read_length(), 0x5152_5354);
    assert_eq!(state.dma_write_length(), 0x6162_6364);
    assert_eq!(state.dp_start(), 0x7172_7374);
    assert_eq!(state.dp_end(), 0x8182_8384);
    assert_eq!(state.dp_current(), 0x9192_9394);
    assert_eq!(state.dp_status(), 0xa1a2_a3a4);
    assert_eq!(state.dp_clock(), 0xb1b2_b3b4);
    assert_eq!(state.dp_busy(), 0xc1c2_c3c4);
    assert_eq!(state.dp_pipe_busy(), 0xd1d2_d3d4);
    assert_eq!(state.dp_tmem_busy(), 0xe1e2_e3e4);
    assert_eq!(state.dp_submissions(), source.dp_submissions.as_slice());

    let mut target_rdram = vec![0u8; 32];
    let mut target = RspMachine::new(&mut target_rdram);
    target.ctx.steps = 0x1122_3344_5566_7788;
    target.restore_architectural_state(state.clone());
    assert_eq!(target.snapshot_architectural_state(), state);
    assert_eq!(
        target.ctx.steps, 0x1122_3344_5566_7788,
        "architectural restore must not replace diagnostic accounting"
    );

    let wrapped = RspMachineState::from_architectural_state(state.clone());
    assert_eq!(wrapped.architectural_state(), &state);
    assert_eq!(wrapped.diagnostic_steps(), 0);
    assert_eq!(wrapped.into_architectural_state(), state);
}

#[test]
fn device_overlay_replaces_only_fabric_owned_registers() {
    let mut rdram = vec![0u8; 32];
    let mut machine = RspMachine::new(&mut rdram);
    populate_distinct_architectural_state(&mut machine);
    machine.dp_submissions.clear();
    let scalar = machine.ctx.r;
    let jump_target = machine.ctx.jump_target;
    let resume_address = machine.ctx.resume_address;
    let resume_delay = machine.ctx.resume_delay;
    let vu = machine.ctx.rsp.clone();
    let diagnostic_steps = machine.ctx.steps;
    let fabric = fn64_runtime::RspExecutionState {
        pc: 0x0abc,
        sp_status: 0x0102_0304,
        sp_semaphore: false,
        sp_dma_mem_addr: fn64_runtime::RspMemAddr::from_register(0x1234),
        sp_dma_dram_addr: fn64_runtime::RdramAddr::from_offset(0x456788),
        sp_dma_readback: fn64_runtime::SpDmaReadback {
            mem_addr: fn64_runtime::RspMemAddr::from_register(0x0238),
            dram_addr: fn64_runtime::RdramAddr::from_offset(0x56_7890),
            length: 0x1110_0ff8,
        },
        dpc_start: 0x100,
        dpc_end: 0x180,
        dpc_current: 0x140,
        dpc_status: 0x3132_3334,
        dpc_clock: 0x4142_4344,
        dpc_busy: 0x5152_5354,
        dpc_pipe_busy: 0x6162_6364,
        dpc_tmem_busy: 0x7172_7374,
    };

    machine.overlay_device_execution_state(fabric);
    let state = machine.snapshot_architectural_state();
    assert_eq!(state.gprs(), &scalar);
    assert_eq!(state.jump_target(), jump_target);
    assert_eq!(state.resume_address(), resume_address);
    assert_eq!(state.resume_delay(), resume_delay);
    assert_eq!(state.vu(), &vu);
    assert_eq!(machine.ctx.steps, diagnostic_steps);
    assert_eq!(state.sp_status(), fabric.sp_status);
    assert_eq!(state.sp_semaphore(), fabric.sp_semaphore);
    assert_eq!(state.dma_mem_address(), 0x1234);
    assert_eq!(state.dma_dram_address(), 0x456788);
    assert_eq!(state.dma_current_mem_address(), 0x0238);
    assert_eq!(state.dma_current_dram_address(), 0x56_7890);
    assert_eq!(state.dma_current_length(), 0x1110_0ff8);
    assert_eq!(state.dp_start(), fabric.dpc_start);
    assert_eq!(state.dp_end(), fabric.dpc_end);
    assert_eq!(state.dp_current(), fabric.dpc_current);
    assert_eq!(state.dp_status(), fabric.dpc_status);
    assert_eq!(state.dp_clock(), fabric.dpc_clock);
    assert_eq!(state.dp_busy(), fabric.dpc_busy);
    assert_eq!(state.dp_pipe_busy(), fabric.dpc_pipe_busy);
    assert_eq!(state.dp_tmem_busy(), fabric.dpc_tmem_busy);
}

#[test]
fn complete_machine_snapshot_keeps_diagnostics_separate() {
    let mut source_rdram = vec![0u8; 32];
    let mut source = RspMachine::new(&mut source_rdram);
    populate_distinct_architectural_state(&mut source);
    let complete = source.snapshot_state();
    let expected_architecture = source.snapshot_architectural_state();
    assert_eq!(complete.architectural_state(), &expected_architecture);
    assert_eq!(complete.diagnostic_steps(), source.ctx.steps);

    let mut target_rdram = vec![0u8; 32];
    let mut target = RspMachine::new(&mut target_rdram);
    target.restore_state(complete);
    assert_eq!(target.snapshot_architectural_state(), expected_architecture);
    assert_eq!(target.ctx.steps, source.ctx.steps);
}

#[test]
fn rdram_write_journal_canonicalizes_backward_and_bridging_spans() {
    let mut rdram = vec![0u8; 0x100];
    let mut machine = RspMachine::new(&mut rdram);

    machine.record_rdram_write(0x80, 8);
    machine.record_rdram_write(0x20, 8);
    assert_eq!(machine.rdram_writes, vec![(0x20, 0x28), (0x80, 0x88)]);

    machine.record_rdram_write(0x28, 0x38);
    machine.record_rdram_write(0x58, 0x28);
    assert_eq!(machine.take_rdram_writes(), vec![(0x20, 0x88)]);
}

#[test]
fn rejected_dma_does_not_enter_diagnostic_journal() {
    let mut rdram = [0; 16];
    let mut machine = RspMachine::new(&mut rdram);
    machine.set_dma_rdram_ranges(std::iter::once(0..8).collect());
    machine.set_dma_dram(8);
    machine.set_dma_mem(0);
    let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        machine.dma_read(7);
    }));
    assert!(rejected.is_err());
    assert!(machine.take_dma_journal().is_empty());
}

#[test]
fn draining_diagnostic_journal_cannot_change_machine_state() {
    let mut rdram = [0; 16];
    let mut machine = RspMachine::new(&mut rdram);
    machine.set_dma_dram(0);
    machine.set_dma_mem(0);
    assert_eq!(machine.dma_read(7), None);
    let before = machine.snapshot_state();
    assert_eq!(
        machine.take_dma_journal(),
        vec![RspDmaJournalEntry {
            direction: RspDmaDirection::Read,
            effective_dram_address: 0,
            sp_mem_address: 0,
            raw_length_descriptor: 7,
        }]
    );
    assert_eq!(machine.snapshot_state(), before);
    assert!(machine.take_dma_journal().is_empty());
}

#[test]
fn restoring_non_memory_state_keeps_rdram_and_its_write_journal_paired() {
    let mut source_rdram = vec![0u8; 32];
    let mut source = RspMachine::new(&mut source_rdram);
    populate_distinct_architectural_state(&mut source);
    let architecture = source.snapshot_architectural_state();
    let complete = source.snapshot_state();

    let mut target_rdram = vec![0u8; 32];
    let mut target = RspMachine::new(&mut target_rdram);
    target.store_w(0, 0x0123_4567);
    target.store_w(4, 0x89ab_cdef);
    target.set_dma_mem(0);
    target.set_dma_dram(0);
    target.dma_write(7);
    assert_eq!(target.rdram_writes, vec![(0, 8)]);
    let written_bytes = target.rdram[0..8].to_vec();

    target.restore_architectural_state(architecture.clone());
    assert_eq!(&target.rdram[0..8], written_bytes.as_slice());
    assert_eq!(target.rdram_writes, vec![(0, 8)]);
    assert_eq!(
        target.dp_submissions, architecture.dp_submissions,
        "queued DPC submissions are architectural and must be restored"
    );

    target.set_dma_mem(0);
    target.set_dma_dram(8);
    target.dma_write(7);
    assert_eq!(target.rdram_writes, vec![(0, 16)]);
    let written_bytes = target.rdram[0..16].to_vec();

    target.restore_state(complete);
    assert_eq!(&target.rdram[0..16], written_bytes.as_slice());
    assert_eq!(target.take_rdram_writes(), vec![(0, 16)]);
}

#[test]
fn architectural_equality_distinguishes_each_owned_field() {
    let mut rdram = vec![0u8; 32];
    let mut machine = RspMachine::new(&mut rdram);
    populate_distinct_architectural_state(&mut machine);
    let baseline = machine.snapshot_architectural_state();

    macro_rules! assert_distinct {
        ($mutation:expr) => {{
            let mut candidate = baseline.clone();
            $mutation(&mut candidate);
            assert_ne!(baseline, candidate);
        }};
    }

    assert_distinct!(|state: &mut RspArchitecturalState| state.gprs[7] ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dma_dram_address ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dma_mem_address ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dma_current_dram_address ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dma_current_mem_address ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dma_current_length ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.jump_target ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.resume_address ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.resume_delay = false);
    assert_distinct!(|state: &mut RspArchitecturalState| state.vu.div_out ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.sp_status ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.sp_semaphore = false);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dma_read_length ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dma_write_length ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dp_start ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dp_end ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dp_current ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dp_status ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dp_clock ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dp_busy ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dp_pipe_busy ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| state.dp_tmem_busy ^= 1);
    assert_distinct!(|state: &mut RspArchitecturalState| {
        let RspDpCommandSource::XbusBytes(bytes) = &mut state.dp_submissions[0].source else {
            panic!("first fixture submission must be XBUS")
        };
        bytes[0] ^= 1;
    });
    assert_distinct!(|state: &mut RspArchitecturalState| state.dp_submissions.reverse());
}

#[test]
fn lqv_sqv_roundtrip_full_quad() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    // Write a known 16-byte pattern into DMEM at 0x00.
    for i in 0..16u32 {
        m.dmem.write_bu(i, (i as u8) + 1);
    }
    // LQV v3, 0(r0): load the whole quad into v3.
    m.vload(VLoadOp::Lqv, 3, 0, 0, 0);
    // Lane 0 = bytes 1,2 -> 0x0102.
    assert_eq!(m.ctx.rsp.regs.r[3][0], 0x0102);
    assert_eq!(m.ctx.rsp.regs.r[3][7], 0x0F10);
    // SQV v3, 0(r0) to a fresh offset (0x20), then read back bytes.
    m.vstore(VStoreOp::Sqv, 3, 0, 0x20, 0);
    for i in 0..16u32 {
        assert_eq!(m.dmem.read_bu(0x20 + i), (i as u8) + 1);
    }
}

#[test]
fn ldv_loads_eight_bytes_at_element() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    for i in 0..8u32 {
        m.dmem.write_bu(0x40 + i, 0xA0 + i as u8);
    }
    // LDV v5[0], 0(base=r0 with base_val 0x40)
    m.vload(VLoadOp::Ldv, 5, 0, 0x40, 0);
    assert_eq!(m.ctx.rsp.regs.r[5][0], 0xA0A1u16 as i16);
    assert_eq!(m.ctx.rsp.regs.r[5][3], 0xA6A7u16 as i16);
    // Upper lanes untouched (still zero).
    assert_eq!(m.ctx.rsp.regs.r[5][4], 0);
}

#[test]
fn mtc2_mfc2_roundtrip_lane() {
    let mut rdram = vec![0u8; 32];
    let mut m = RspMachine::new(&mut rdram);
    m.mtc2(7, 4, 0x1234); // write element 4 (lane 2) of v7
    assert_eq!(m.ctx.rsp.regs.r[7][2], 0x1234);
    assert_eq!(m.mfc2(7, 4) as u16, 0x1234);
}

#[test]
fn mfc2_wraps_from_byte_element_15_and_mtc2_does_not() {
    let mut rdram = vec![0u8; 16];
    let mut m = RspMachine::new(&mut rdram);
    m.mtc2(7, 0, 0x5678);
    m.mtc2(7, 15, 0x1234);
    let bytes = vec_to_bytes(&m.ctx.rsp.regs.r[7]);
    assert_eq!((bytes[15], bytes[0]), (0x12, 0x56));
    assert_eq!(m.mfc2(7, 15) as u16, 0x1256);
}

#[test]
fn cfc2_ctc2_roundtrip_vcc() {
    let mut rdram = vec![0u8; 16];
    let mut m = RspMachine::new(&mut rdram);
    m.ctc2(1, 0x00AB);
    assert_eq!(m.ctc2_read_vcc(), 0x00AB);
    assert_eq!(m.cfc2(1) as u16, 0x00AB);
}

#[test]
fn dma_read_copies_rdram_into_dmem() {
    let mut rdram = vec![0u8; 0x1000];
    for i in 0..64usize {
        rdram[0x200 + i] = i as u8;
    }
    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_dram(0x200);
    m.set_dma_mem(0x080);
    let swap = m.dma_read(63); // 63+1 = 64 bytes
    assert!(swap.is_none());
    // DMA copies FLAT bytes into DMEM (no swizzle at the DMA layer —
    // the ^3/^2 swizzle is imposed only by the sub-word RSP_MEM_*
    // accessors). So compare the flat backing store byte-for-byte.
    for i in 0..64usize {
        assert_eq!(m.dmem.as_bytes()[0x080 + i], i as u8);
    }
}

#[test]
fn dma_read_preserves_guest_byte_order_between_native_word_stores() {
    let mut rdram = vec![0u8; 0x1000];
    write_rdram_word(&mut rdram, 0x200, 0xAABB_CCDD);
    write_rdram_word(&mut rdram, 0x204, 0x1122_3344);

    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_dram(0x200);
    m.set_dma_mem(0x080);
    assert_eq!(m.dma_read(7), None);

    assert_eq!(m.load_w(0x080), 0xAABB_CCDD);
    assert_eq!(m.load_hu(0x080), 0xAABB);
    assert_eq!(m.load_hu(0x082), 0xCCDD);
    assert_eq!(
        [0x080, 0x081, 0x082, 0x083].map(|addr| m.load_bu(addr) as u8),
        [0xAA, 0xBB, 0xCC, 0xDD],
        "raw DMA is correct only if RSP DMEM and RDRAM expose the same logical byte order"
    );
}

#[cfg(feature = "field-costs")]
#[test]
fn field_costs_track_dma_reads_writes_and_deferred_imem_completions() {
    use fn64_runtime::field_costs::{begin, begin_segment, finish, finish_segment, Sound};

    let mut rdram = vec![0u8; 0x1000];
    let mut machine = RspMachine::new(&mut rdram);
    let mut imem = [0u8; DMEM_SIZE];
    let mut check = |operation: fn(&mut RspMachine<'_>, &mut [u8; DMEM_SIZE])| {
        begin(|| None);
        begin_segment();
        operation(&mut machine, &mut imem);
        finish_segment(true, false, false, 1);
        assert_eq!(finish().audio[3].parts[Sound::Dma as usize].calls, 1);
    };
    check(|m, _| assert_eq!(m.dma_read(7), None));
    check(|m, _| assert_eq!(m.dma_write(7), None));
    check(|m, _| {
        m.set_dma_mem(0x1020);
        assert_eq!(m.dma_read(7), Some(RspExitReason::SwapOverlay));
    });
    check(|m, imem| m.complete_imem_dma(imem));
    check(|m, _| {
        m.set_dma_mem(0x1020);
        assert_eq!(m.dma_write(7), Some(RspExitReason::ImemDmaWrite));
    });
    check(|m, imem| m.complete_imem_dma_write(imem));
}

#[test]
fn dma_write_preserves_guest_byte_order_for_rdram_consumers() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.store_w(0x080, 0x7F01_80FF);
    m.store_w(0x084, 0x1234_FEDC);
    m.set_dma_mem(0x080);
    m.set_dma_dram(0x200);
    m.dma_write(7);

    assert_eq!(read_rdram_i16(m.rdram, 0x200), 0x7F01);
    assert_eq!(read_rdram_i16(m.rdram, 0x202) as u16, 0x80FF);
    assert_eq!(
        [0x200, 0x201, 0x202, 0x203].map(|addr| read_rdram_u8(m.rdram, addr)),
        [0x7F, 0x01, 0x80, 0xFF],
        "AI/RDRAM readers must observe the PCM bytes in guest order after RSP DMA write"
    );
}

#[test]
fn dma_read_into_imem_signals_overlay_swap() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_mem(0x1000); // IMEM bit set
    assert_eq!(m.dma_read(0), Some(RspExitReason::SwapOverlay));
}

#[test]
fn imem_overlay_completion_replaces_logical_words_and_advances_dma() {
    let mut rdram = vec![0u8; 0x1000];
    write_rdram_word(&mut rdram, 0x200, 0x3C01_1234);
    write_rdram_word(&mut rdram, 0x204, 0x3421_5678);
    let mut m = RspMachine::new(&mut rdram);
    let mut imem = [0xAA; DMEM_SIZE];
    m.set_dma_dram(0x200);
    m.set_dma_mem(0x1020);
    assert_eq!(m.dma_read(7), Some(RspExitReason::SwapOverlay));

    m.complete_imem_dma(&mut imem);

    assert_eq!(
        &imem[0x20..0x28],
        &[0x3C, 0x01, 0x12, 0x34, 0x34, 0x21, 0x56, 0x78]
    );
    assert_eq!(m.read_cp0(0), 0x1028);
    assert_eq!(m.read_cp0(1), 0x208);
}

#[test]
fn dma_write_from_imem_defers_to_the_host_without_touching_rdram() {
    let mut rdram = vec![0x55u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.dmem.as_bytes_mut()[0x20..0x28].fill(0xEE);
    m.set_dma_dram(0x200);
    m.set_dma_mem(0x1020);
    assert_eq!(m.write_cp0(3, 7), Some(RspExitReason::ImemDmaWrite));
    assert_eq!(m.ctx.dma_mem_address, 0x1020);
    assert_eq!(m.ctx.dma_dram_address, 0x200);
    assert!(m.take_rdram_writes().is_empty());
    assert!(m.rdram.iter().all(|&byte| byte == 0x55));
}

#[test]
fn imem_write_completion_copies_logical_imem_words_and_keeps_the_imem_select() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.dmem.as_bytes_mut()[0x20..0x28].fill(0xEE);
    let mut imem = [0u8; DMEM_SIZE];
    imem[0x20..0x28].copy_from_slice(&[0x3C, 0x01, 0x12, 0x34, 0x34, 0x21, 0x56, 0x78]);
    m.set_dma_dram(0x200);
    m.set_dma_mem(0x1020);
    assert_eq!(m.dma_write(7), Some(RspExitReason::ImemDmaWrite));

    m.complete_imem_dma_write(&imem);

    assert_eq!(read_rdram_word(m.rdram, 0x200), 0x3C01_1234);
    assert_eq!(read_rdram_word(m.rdram, 0x204), 0x3421_5678);
    assert_eq!(m.take_rdram_writes(), vec![(0x200, 0x208)]);
    assert_eq!(m.read_cp0(0), 0x1028);
    assert_eq!(m.read_cp0(1), 0x208);
}

#[test]
fn pending_imem_dma_span_tracks_aligned_rectangular_and_wrapped_destinations() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_mem(0x1ffb);
    let descriptor = 7 | (1 << 12) | (8 << 20);
    assert_eq!(m.dma_read(descriptor), Some(RspExitReason::SwapOverlay));

    let span = m.pending_imem_dma_span();
    assert!(span.contains_pc(0x1ff8));
    assert!(span.contains_pc(0x1ffc));
    assert!(span.contains_pc(0x1000));
    assert!(span.contains_pc(0x1004));
    assert!(!span.contains_pc(0x1008));
    assert!(!span.contains_pc(0x1ff4));
}

#[test]
fn pending_imem_dma_span_covering_a_bank_contains_every_pc() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_mem(0x1180);
    let descriptor = 0x0fff;
    assert_eq!(m.dma_read(descriptor), Some(RspExitReason::SwapOverlay));
    let span = m.pending_imem_dma_span();
    assert!([0x1000, 0x117c, 0x1180, 0x1ffc]
        .into_iter()
        .all(|pc| span.contains_pc(pc)));
}

#[test]
fn dma_applies_eight_byte_alignment_count_and_skip() {
    let mut rdram = vec![0u8; 0x1000];
    for i in 0..8usize {
        rdram[0x100 + i] = 0x10 + i as u8;
        rdram[0x110 + i] = 0x20 + i as u8;
    }
    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_dram(0x103);
    m.set_dma_mem(0x023);
    // length=8 bytes, count=2 lines, skip=8 bytes.
    let descriptor = 7 | (1 << 12) | (8 << 20);
    assert_eq!(m.dma_read(descriptor), None);
    assert_eq!(
        &m.dmem.as_bytes()[0x20..0x28],
        &(0x10u8..0x18).collect::<Vec<_>>()
    );
    assert_eq!(
        &m.dmem.as_bytes()[0x28..0x30],
        &(0x20u8..0x28).collect::<Vec<_>>()
    );
    assert_eq!(m.read_cp0(0), 0x30);
    // Skip separates rows; it does not follow the last one.
    assert_eq!(m.read_cp0(1), 0x118);
}

#[test]
#[should_panic(
    expected = "RSP DMA read line 1 range [0x001008, 0x001010) is outside admitted RDRAM ranges [0..4108]"
)]
fn dma_read_traps_when_a_rectangular_line_exceeds_physical_rdram() {
    let mut rdram = vec![0u8; 0x2000];
    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_rdram_ranges(std::iter::once(0..0x100c).collect());
    m.set_dma_dram(0x1000);
    m.set_dma_mem(0);
    m.dma_read(7 | (1 << 12));
}

#[test]
fn dma_read_past_installed_rdram_returns_zero_and_is_reported() {
    let mut rdram = vec![0xAAu8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    // 0x2948 is past the 0x1000-byte backing, as 0x87_2948 is past 8 MiB.
    m.set_dma_dram(0x2948);
    m.set_dma_mem(0x080);
    m.dmem.as_bytes_mut()[0x080..0x088].fill(0x55);
    assert_eq!(m.dma_read(7), None);
    assert_eq!(&m.dmem.as_bytes()[0x080..0x088], &[0u8; 8]);
    assert_eq!(
        m.take_unpopulated_dma(),
        vec![RspUnpopulatedDma {
            direction: RspDmaDirection::Read,
            first_dram_address: 0x2948,
            bytes: 8,
        }]
    );
    assert!(m.take_unpopulated_dma().is_empty());
}

#[test]
fn dma_read_straddling_the_end_of_rdram_splits_populated_and_zero() {
    let mut rdram = vec![0u8; 0x1000];
    rdram[0xFF8..0x1000].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_dram(0xFF8);
    m.set_dma_mem(0);
    assert_eq!(m.dma_read(15), None); // 16 bytes: 8 populated, 8 past the end
    assert_eq!(&m.dmem.as_bytes()[0..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(&m.dmem.as_bytes()[8..16], &[0u8; 8]);
    let reported = m.take_unpopulated_dma();
    assert_eq!(reported.len(), 1);
    assert_eq!((reported[0].first_dram_address, reported[0].bytes), (0x1000, 8));
}

#[test]
fn dma_write_past_installed_rdram_is_discarded_and_populated_lines_still_land() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.dmem.as_bytes_mut()[0..32].fill(0xC3);
    // Two 8-byte lines: the first ends at 0x1000 (populated), the second is past it.
    m.set_dma_dram(0xFF8);
    m.set_dma_mem(0);
    m.dma_write(7 | (1 << 12));
    assert_eq!(&m.rdram[0xFF8..0x1000], &[0xC3u8; 8]);
    assert_eq!(
        m.take_unpopulated_dma(),
        vec![RspUnpopulatedDma {
            direction: RspDmaDirection::Write,
            first_dram_address: 0x1000,
            bytes: 8,
        }]
    );
    assert_eq!(m.take_rdram_writes(), vec![(0xFF8, 0x1000)]);
}

#[test]
fn dma_read_accepts_an_explicit_static_overlay_alias() {
    let mut rdram = vec![0u8; 0x2000];
    rdram[0x1800..0x1808].copy_from_slice(b"OVERLAY!");
    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_rdram_ranges(vec![0..0x1000, 0x1800..0x1810]);
    m.set_dma_dram(0x1800);
    m.set_dma_mem(0x80);

    assert_eq!(m.dma_read(7), None);
    assert_eq!(&m.dmem.as_bytes()[0x80..0x88], b"OVERLAY!");
}

#[test]
fn cp0_status_break_semaphore_and_dp_registers_are_observable() {
    let mut rdram = vec![0u8; 32];
    let mut m = RspMachine::new(&mut rdram);

    // SP_STATUS write commands: set HALT, set SIG0, then clear HALT.
    assert_eq!(
        m.write_cp0(4, (1 << 1) | (1 << 10)),
        Some(RspExitReason::Halted)
    );
    assert_eq!(m.read_cp0(4) & ((1 << 0) | (1 << 7)), (1 << 0) | (1 << 7));
    m.write_cp0(4, 1 << 0);
    assert_eq!(m.read_cp0(4) & 1, 0);
    m.break_rsp();
    assert_eq!(m.read_cp0(4) & 3, 3, "BREAK sets HALT and BROKE");

    assert_eq!(m.read_cp0(7), 0, "first semaphore read returns clear");
    assert_eq!(m.read_cp0(7), 1, "read atomically sets semaphore");
    m.write_cp0(7, 0xFFFF_FFFF);
    assert_eq!(m.read_cp0(7), 0, "any semaphore write clears it");

    m.write_cp0(8, 0x00000F);
    m.write_cp0(9, 0x00001F);
    assert_eq!(m.read_cp0(8), 0x000008);
    assert_eq!(m.read_cp0(9), 0x000018);
    assert_eq!(
        m.read_cp0(10),
        0x000018,
        "RDP command DMA completes synchronously"
    );
    assert_eq!(m.read_cp0(5), 0);
    assert_eq!(m.read_cp0(6), 0);
    let submissions = m.take_dp_submissions();
    assert_eq!(submissions.len(), 1);
    assert_eq!(submissions[0].dp_end_step(), Some(RspDpEndStep::new(0)));
    assert_eq!(
        submissions.into_iter().next().unwrap().into_parts(),
        RspDpSubmission::from_rdram_words(0x000008, 0x000018, vec![0; 4]).into_parts()
    );
    m.write_cp0(11, 1 << 1);
    m.write_cp0(8, 0x80);
    m.write_cp0(9, 0x100);
    assert!(m.take_dp_submissions()[0].is_xbus());
}

#[test]
fn frozen_dpc_fetches_the_latest_range_once_on_rsp_release() {
    let mut rdram = [0; 32];
    let mut m = RspMachine::new(&mut rdram);
    m.write_cp0(11, 1 << 3);
    m.write_cp0(8, 8);
    m.write_cp0(9, 16);
    m.write_cp0(9, 24);
    assert_eq!(m.read_cp0(10), 8);
    assert_eq!(m.read_cp0(9), 24);
    assert!(m.take_dp_submissions().is_empty());

    m.rdram[8..12].copy_from_slice(&42u32.to_ne_bytes());
    m.write_cp0(11, 1 << 2);
    m.write_cp0(11, 1 << 2);
    assert_eq!(m.read_cp0(10), 24);
    let runs = m.take_dp_submissions();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs.into_iter().next().unwrap().into_parts(),
        RspDpSubmission::from_rdram_words(8, 24, vec![42, 0, 0, 0]).into_parts()
    );
}

#[test]
fn dpc_end_advances_submit_only_unconsumed_fifo_bytes() {
    let mut rdram = vec![0u8; 0x200];
    let mut m = RspMachine::new(&mut rdram);

    m.write_cp0(8, 0x180);
    m.write_cp0(9, 0x180);
    assert!(
        m.take_dp_submissions().is_empty(),
        "START == END initializes an empty command FIFO"
    );

    m.write_cp0(9, 0x1a0);
    m.write_cp0(9, 0x1c8);
    let submissions = m.take_dp_submissions();
    assert_eq!(submissions.len(), 2);
    assert_eq!(submissions[0].dp_end_step(), Some(RspDpEndStep::new(0)));
    assert_eq!(submissions[1].dp_end_step(), Some(RspDpEndStep::new(0)));
    assert_eq!(
        submissions
            .into_iter()
            .map(RspDpSubmission::into_parts)
            .collect::<Vec<_>>(),
        vec![
            RspDpSubmission::from_rdram_words(0x180, 0x1a0, vec![0; 8]).into_parts(),
            RspDpSubmission::from_rdram_words(0x1a0, 0x1c8, vec![0; 10]).into_parts(),
        ],
        "each END write starts at CURRENT rather than replaying from START"
    );
    assert_eq!(m.read_cp0(10), 0x1c8);
}

#[test]
fn xbus_captures_first_and_last_words_once_at_end() {
    let mut m = RspMachine::new(&mut []);
    m.write_cp0(11, 2);
    for (start, command) in [(0, *b"first123"), (0xff8, *b"last4567")] {
        let end = start + 8;
        for (offset, byte) in command.into_iter().enumerate() {
            m.dmem.write_bu(start + offset as u32, byte);
        }
        m.write_cp0(8, start);
        m.write_cp0(9, start);
        assert!(m.dp_submissions.is_empty());
        let step = RspDpEndStep::new(41);
        m.write_cp0_at_step(9, end, step);
        let expected = RspDpCommandSource::XbusBytes(command.to_vec());
        assert_eq!(m.dp_submissions[0].source(), &expected);
        m.load_dmem_logical(&[0xaa; DMEM_SIZE]);
        m.write_cp0_at_step(9, end, RspDpEndStep::new(42));
        assert_eq!(
            (m.read_cp0(8), m.read_cp0(9), m.read_cp0(10)),
            (start, end, end)
        );
        let submissions = m.take_dp_submissions();
        assert_eq!(submissions.len(), 1);
        let submission = &submissions[0];
        assert_eq!((submission.start, submission.end), (start, end));
        assert_eq!(submission.dp_end_step(), Some(step));
        assert_eq!(submission.source(), &expected);
    }
}

#[test]
fn a_reversed_range_is_neither_a_wrap_nor_a_submission() {
    for status in [1, 2] {
        let mut rdram = vec![0u8; 0x100];
        let mut m = RspMachine::new(&mut rdram);
        m.write_cp0(11, status);
        m.write_cp0(8, 0x20);
        assert_eq!(m.write_cp0(9, 0x10), None);
        assert_eq!((m.read_cp0(8), m.read_cp0(9), m.read_cp0(10)), (0x20, 0x10, 0x20));
        assert!(m.take_dp_submissions().is_empty());
    }
}

/// A boot that writes END below the previous task's CURRENT (here END=0)
/// runs no commands; the next START/END pair opens a fresh stream.
#[test]
fn an_end_below_current_runs_nothing_and_the_next_stream_still_submits() {
    let mut rdram = vec![0u8; 0x400];
    let mut m = RspMachine::new(&mut rdram);
    m.write_cp0(8, 0x100);
    m.write_cp0(9, 0x108);
    assert_eq!(m.take_dp_submissions().len(), 1);

    assert_eq!(m.write_cp0(9, 0), None);
    assert_eq!((m.read_cp0(9), m.read_cp0(10)), (0, 0x108));
    assert!(m.take_dp_submissions().is_empty());

    m.write_cp0(8, 0x200);
    m.write_cp0(9, 0x208);
    let submissions = m.take_dp_submissions();
    assert_eq!(submissions.len(), 1);
    assert_eq!((submissions[0].start, submissions[0].end), (0x200, 0x208));
}

#[test]
#[should_panic(expected = "exceeds DMEM")]
fn xbus_rejects_crossing_the_bank() {
    let mut m = RspMachine::new(&mut []);
    m.write_cp0(11, 2);
    m.write_cp0(8, 0xff8);
    m.write_cp0(9, 0x1008);
}

#[test]
#[should_panic(expected = "lies above CURRENT")]
fn xbus_rejects_an_oversized_range_before_reading() {
    let mut m = RspMachine::new(&mut []);
    m.write_cp0(11, 2);
    m.write_cp0(8, 0);
    m.write_cp0(9, 0x1008);
}

#[test]
#[should_panic(expected = "RSP XBUS DPC range [0x1000, 0x1008) exceeds DMEM")]
fn xbus_does_not_alias_a_second_bank_to_the_first() {
    let mut m = RspMachine::new(&mut []);
    m.write_cp0(11, 2);
    m.write_cp0(8, 0x1000);
    m.write_cp0(9, 0x1008);
}

/// A ucode that reads DPC_CLOCK and writes it to DPC_END with XBUS set
/// (159dde164c47 at a task start whose CLOCK has its low 13 bits clear)
/// names a range longer than DMEM. It fetches nothing, END keeps its DMEM
/// offset, and the next END inside DMEM resumes from CURRENT.
#[test]
fn an_xbus_end_more_than_dmem_past_current_fetches_nothing() {
    let mut m = RspMachine::new(&mut []);
    m.dp_clock = 0x00d8_a000;
    m.write_cp0(11, 2);
    m.write_cp0(8, 0xac8);
    let clock = m.read_cp0(12);
    m.write_cp0(9, clock);
    assert!(m.dp_submissions.is_empty());
    assert_eq!((m.read_cp0(9), m.read_cp0(10)), (0, 0xac8));
    assert_eq!(m.take_xbus_ranges_longer_than_dmem(), 1);
    m.write_cp0(9, 0xad0);
    assert_eq!(m.dp_submissions.len(), 1);
    assert_eq!((m.dp_submissions[0].start, m.dp_submissions[0].end), (0xac8, 0xad0));
    assert_eq!(m.take_xbus_ranges_longer_than_dmem(), 0);
}

#[test]
#[should_panic(expected = "lies above CURRENT")]
fn an_xbus_end_more_than_dmem_past_current_with_an_offset_above_it_traps() {
    let mut m = RspMachine::new(&mut []);
    m.write_cp0(11, 2);
    m.write_cp0(8, 0x10);
    m.write_cp0(9, 0x0001_0800);
}

#[test]
fn rdram_dpc_can_cross_the_xbus_boundary() {
    let mut rdram = [0; 0x1008];
    write_rdram_word(&mut rdram, 0xff8, 0x1122_3344);
    write_rdram_word(&mut rdram, 0x1004, 0x5566_7788);
    let mut m = RspMachine::new(&mut rdram);
    m.write_cp0(8, 0xff8);
    m.write_cp0(9, 0x1008);
    m.write_cp0(9, 0x1008);
    let submissions = m.take_dp_submissions();
    assert_eq!(submissions.len(), 1);
    assert_eq!(
        submissions[0].source(),
        &RspDpCommandSource::RdramWords(vec![0x1122_3344, 0, 0, 0x5566_7788])
    );
}

#[test]
fn rdram_dpc_submission_owns_the_words_visible_at_cmd_end() {
    let mut rdram = vec![0u8; 0x200];
    write_rdram_word(&mut rdram, 0x100, 0x1122_3344);
    write_rdram_word(&mut rdram, 0x104, 0x5566_7788);
    let mut machine = RspMachine::new(&mut rdram);
    machine.write_cp0(8, 0x100);
    machine.write_cp0(9, 0x108);
    write_rdram_word(machine.rdram, 0x100, 0xdead_beef);

    let submission = machine.take_dp_submissions().pop().unwrap();
    assert_eq!(
        submission.source(),
        &RspDpCommandSource::RdramWords(vec![0x1122_3344, 0x5566_7788])
    );
}

#[test]
fn deferred_dpc_history_retains_the_typed_dp_end_step() {
    let mut rdram = vec![0u8; 0x200];
    let mut machine = RspMachine::new(&mut rdram);
    machine.write_cp0_at_step(8, 0x100, RspDpEndStep::new(40));
    machine.write_cp0_at_step(9, 0x108, RspDpEndStep::new(41));

    let history = machine.take_deferred_dpc_history();

    assert_eq!(history.submissions().len(), 1);
    assert_eq!(
        history.submissions()[0].dp_end_step(),
        Some(RspDpEndStep::new(41))
    );
}

fn submit_empty_rdram_command(machine: &mut RspMachine<'_>, start: u32) -> RspRdramReadEpoch {
    machine.write_cp0(8, start);
    machine.write_cp0(9, start + 8);
    machine.dp_submissions.last().unwrap().read_epoch()
}

fn dma_row_from_dmem(machine: &mut RspMachine<'_>, dram: u32, bytes: &[u8; 8]) {
    machine.dmem.as_bytes_mut()[0x40..0x48].copy_from_slice(bytes);
    machine.set_dma_dram(dram);
    machine.set_dma_mem(0x40);
    machine.dma_write(7);
}

#[test]
fn temporal_rdram_history_reconstructs_overlapping_dma_rows_in_reverse() {
    let mut rdram = vec![0u8; 0x200];
    rdram[0x80..0x90].copy_from_slice(b"abcdefghijklmnop");
    let first_epoch;
    let second_epoch;
    let mut history;
    {
        let mut machine = RspMachine::new(&mut rdram);
        first_epoch = submit_empty_rdram_command(&mut machine, 0x100);
        dma_row_from_dmem(&mut machine, 0x80, b"ABCDEFGH");
        machine.write_cp0(8, 0x108);
        machine.write_cp0(9, 0x110);
        second_epoch = machine.dp_submissions.last().unwrap().read_epoch();
        dma_row_from_dmem(&mut machine, 0x88, b"IJKLMNOP");
        dma_row_from_dmem(&mut machine, 0x80, b"12345678");
        history = machine.take_deferred_dpc_history();
    }
    assert_eq!(first_epoch.get(), 1);
    assert_eq!(second_epoch.get(), 2);
    assert_eq!(history.before_image_count(), 3);
    assert_eq!(history.before_image_byte_len(), 24);
    assert_eq!(history.take_submissions().len(), 2);
    let mut first = [0u8; 16];
    history
        .copy_storage_at(first_epoch, &rdram, 0x80, &mut first)
        .unwrap();
    assert_eq!(&first, b"abcdefghijklmnop");
    let mut second = [0u8; 16];
    history
        .copy_storage_at(second_epoch, &rdram, 0x80, &mut second)
        .unwrap();
    assert_eq!(&second, b"ABCDEFGHijklmnop");
    assert!(
        history.has_writes_after(first_epoch, 0x80, 0x88),
        "range 0x80..0x88 was overwritten after first_epoch"
    );
    assert!(
        history.has_writes_after(second_epoch, 0x88, 0x90),
        "range 0x88..0x90 was overwritten after second_epoch"
    );
    assert!(
        !history.has_writes_after(first_epoch, 0x90, 0xa0),
        "disjoint range 0x90..0xa0 had no writes after first_epoch"
    );
    assert!(
        !history.has_writes_after(history.current_epoch(), 0x80, 0x90),
        "current_epoch has no subsequent writes"
    );
}

#[test]
fn temporal_rdram_history_refuses_same_length_unrelated_storage() {
    let mut rdram = vec![0u8; 0x200];
    let epoch;
    let history;
    {
        let mut machine = RspMachine::new(&mut rdram);
        epoch = submit_empty_rdram_command(&mut machine, 0x100);
        dma_row_from_dmem(&mut machine, 0x80, b"ABCDEFGH");
        history = machine.take_deferred_dpc_history();
    }
    let unrelated = rdram.clone();
    let mut out = [0u8; 8];
    assert!(matches!(
        history.copy_storage_at(epoch, &unrelated, 0x80, &mut out),
        Err(RspRdramHistoryError::StorageIdentityMismatch { .. })
    ));
}

#[test]
fn temporal_history_capacity_checks_both_exact_boundaries_without_allocating() {
    assert_eq!(
        checked_temporal_history_growth(
            MAX_TEMPORAL_BEFORE_IMAGES - 1,
            MAX_TEMPORAL_BEFORE_IMAGE_BYTES - 8,
            8,
        ),
        Ok(MAX_TEMPORAL_BEFORE_IMAGE_BYTES)
    );
    assert_eq!(
        checked_temporal_history_growth(
            MAX_TEMPORAL_BEFORE_IMAGES,
            MAX_TEMPORAL_BEFORE_IMAGE_BYTES - 8,
            8,
        ),
        Err(TemporalHistoryCapacityError::EntryLimit {
            current: MAX_TEMPORAL_BEFORE_IMAGES,
            added: 1,
            limit: MAX_TEMPORAL_BEFORE_IMAGES,
        })
    );
    assert_eq!(
        checked_temporal_history_growth(0, MAX_TEMPORAL_BEFORE_IMAGE_BYTES - 7, 8),
        Err(TemporalHistoryCapacityError::ByteLimit {
            current: MAX_TEMPORAL_BEFORE_IMAGE_BYTES - 7,
            added: 8,
            limit: MAX_TEMPORAL_BEFORE_IMAGE_BYTES,
        })
    );
}

#[test]
fn submissions_only_drain_cannot_discard_temporal_before_images() {
    let mut rdram = vec![0u8; 0x200];
    let mut machine = RspMachine::new(&mut rdram);
    submit_empty_rdram_command(&mut machine, 0x100);
    dma_row_from_dmem(&mut machine, 0x80, b"ABCDEFGH");
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        machine.take_dp_submissions();
    }))
    .expect_err("the legacy drain must not separate submissions from history");
    let message = failure
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| failure.downcast_ref::<&str>().copied())
        .unwrap();
    assert!(message.contains("use take_deferred_dpc_history"));
    assert_eq!(machine.dp_submissions.len(), 1);
    assert_eq!(machine.rdram_before_images.len(), 1);
}

fn write_rdram_word(rdram: &mut [u8], offset: usize, value: u32) {
    rdram[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
}

fn read_rdram_word(rdram: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(rdram[offset..offset + 4].try_into().unwrap())
}

fn read_rdram_i16(rdram: &[u8], offset: usize) -> i16 {
    let o = offset ^ 2;
    i16::from_ne_bytes([rdram[o], rdram[o + 1]])
}

fn read_rdram_u8(rdram: &[u8], offset: usize) -> u8 {
    rdram[offset ^ 3]
}

#[test]
fn all_fixed_width_vector_load_store_sizes_are_element_addressed() {
    let mut rdram = vec![0u8; 16];
    let mut m = RspMachine::new(&mut rdram);
    let cases = [
        (VLoadOp::Lbv, VStoreOp::Sbv, 1usize),
        (VLoadOp::Lsv, VStoreOp::Ssv, 2),
        (VLoadOp::Llv, VStoreOp::Slv, 4),
        (VLoadOp::Ldv, VStoreOp::Sdv, 8),
    ];
    for (load, store, count) in cases {
        for i in 0..count {
            m.dmem.write_bu(0x100 + i as u32, 0x80 + i as u8);
        }
        m.ctx.rsp.regs.r[3] = [0; 8];
        m.vload(load, 3, 4, 0x100, 0);
        m.vstore(store, 3, 4, 0x180, 0);
        for i in 0..count {
            assert_eq!(m.dmem.read_bu(0x180 + i as u32), 0x80 + i as u8);
        }
    }
}

#[test]
fn quad_and_rest_pair_crosses_an_unaligned_boundary() {
    let mut rdram = vec![0u8; 16];
    let mut m = RspMachine::new(&mut rdram);
    for i in 0..16u32 {
        m.dmem.write_bu(0x105 + i, i as u8);
    }
    m.vload(VLoadOp::Lqv, 4, 0, 0x105, 0);
    m.vload(VLoadOp::Lrv, 4, 0, 0x115, 0);
    assert_eq!(
        vec_to_bytes(&m.ctx.rsp.regs.r[4]),
        core::array::from_fn(|i| i as u8)
    );

    m.vstore(VStoreOp::Sqv, 4, 0, 0x305, 0);
    m.vstore(VStoreOp::Srv, 4, 0, 0x315, 0);
    for i in 0..16u32 {
        assert_eq!(m.dmem.read_bu(0x305 + i), i as u8);
    }
}

#[test]
fn quad_and_rest_stores_wrap_nonzero_byte_elements() {
    let mut rdram = vec![0u8; 16];
    let mut m = RspMachine::new(&mut rdram);
    m.ctx.rsp.regs.r[4] = bytes_to_vec(&core::array::from_fn(|i| i as u8));

    m.vstore(VStoreOp::Sqv, 4, 14, 0x305, 0);
    for i in 0..11u32 {
        assert_eq!(m.dmem.read_bu(0x305 + i), ((14 + i) & 15) as u8);
    }

    m.vstore(VStoreOp::Srv, 4, 14, 0x32F, 0);
    for i in 0..15u32 {
        assert_eq!(m.dmem.read_bu(0x320 + i), ((15 + i) & 15) as u8);
    }
}

#[test]
fn packed_half_and_fourth_vector_transfers_match_bit_positions() {
    let mut rdram = vec![0u8; 16];
    let mut m = RspMachine::new(&mut rdram);
    for i in 0..8u32 {
        m.dmem.write_bu(0x100 + i, 0x10 + i as u8);
        m.dmem.write_bu(0x200 + i * 2, 0x20 + i as u8);
    }
    m.vload(VLoadOp::Lpv, 1, 0, 0x100, 0);
    m.vstore(VStoreOp::Spv, 1, 0, 0x140, 0);
    m.vload(VLoadOp::Luv, 2, 0, 0x100, 0);
    m.vstore(VStoreOp::Suv, 2, 0, 0x150, 0);
    for i in 0..8u32 {
        assert_eq!(
            m.ctx.rsp.regs.r[1][i as usize] as u16,
            (0x10 + i as u16) << 8
        );
        assert_eq!(
            m.ctx.rsp.regs.r[2][i as usize] as u16,
            (0x10 + i as u16) << 7
        );
        assert_eq!(m.dmem.read_bu(0x140 + i), 0x10 + i as u8);
        assert_eq!(m.dmem.read_bu(0x150 + i), 0x10 + i as u8);
    }

    m.vload(VLoadOp::Lhv, 3, 0, 0x200, 0);
    m.vstore(VStoreOp::Shv, 3, 0, 0x240, 0);
    for i in 0..8u32 {
        assert_eq!(
            m.ctx.rsp.regs.r[3][i as usize] as u16,
            (0x20 + i as u16) << 7
        );
        assert_eq!(m.dmem.read_bu(0x240 + i * 2), 0x20 + i as u8);
    }

    for i in 0..4u32 {
        m.dmem.write_bu(0x280 + i * 4, 0x30 + i as u8);
    }
    m.vload(VLoadOp::Lfv, 4, 8, 0x280, 0);
    m.vstore(VStoreOp::Sfv, 4, 8, 0x2C0, 0);
    for i in 0..4u32 {
        assert_eq!(
            m.ctx.rsp.regs.r[4][4 + i as usize] as u16,
            (0x30 + i as u16) << 7
        );
        assert_eq!(m.dmem.read_bu(0x2C0 + i * 4), 0x30 + i as u8);
    }
}

#[test]
fn transpose_and_wrapped_store_cover_register_and_row_rotation() {
    let mut rdram = vec![0u8; 16];
    let mut m = RspMachine::new(&mut rdram);
    for i in 0..8u32 {
        m.dmem.write_h(0x300 + i * 2, (0x4000 + i) as i16);
    }
    m.vload(VLoadOp::Ltv, 8, 4, 0x300, 0);
    for i in 0..8usize {
        assert_eq!(m.ctx.rsp.regs.r[8 + i][(6 + i) & 7], (0x4000 + i) as i16);
    }
    m.vstore(VStoreOp::Stv, 8, 4, 0x340, 0);
    for i in 0..8u32 {
        assert_eq!(
            m.dmem.read_hu(0x340 + ((12 + i * 2) & 0xF)),
            0x4000 + i as u16
        );
    }

    m.ctx.rsp.regs.r[5] =
        core::array::from_fn(|i| u16::from_be_bytes([i as u8 * 2, i as u8 * 2 + 1]) as i16);
    let source = vec_to_bytes(&m.ctx.rsp.regs.r[5]);
    m.vstore(VStoreOp::Swv, 5, 3, 0x385, 0);
    for i in 0..16usize {
        assert_eq!(
            m.dmem.read_bu(0x380 + ((5 + i) & 0xF) as u32),
            source[(3 + i) & 0xF]
        );
    }
}

#[test]
fn boot_sets_stack_pointer() {
    let mut rdram = vec![0u8; 16];
    let m = RspMachine::new(&mut rdram);
    assert_eq!(m.reg(1), 0xFC0);
    assert_eq!(m.reg(0), 0); // r0 hardwired zero
}

#[test]
fn mtc0_sp_status_conflicting_halt_and_intr_pairs_are_noops_and_sequence_tracks_latest() {
    use fn64_runtime::device::{SP_CLR_HALT, SP_CLR_INTR, SP_SET_HALT, SP_SET_INTR};

    let mut rdram = vec![0u8; 16];
    let mut m = RspMachine::new(&mut rdram);
    assert_eq!(m.take_sp_interrupt_effect(), None);

    // HALT conflicting pair is a no-op from both initial states (clear and set).
    m.write_cp0(4, SP_CLR_HALT);
    assert_eq!(m.sp_status() & 1, 0);
    m.write_cp0(4, SP_CLR_HALT | SP_SET_HALT);
    assert_eq!(m.sp_status() & 1, 0);

    m.write_cp0(4, SP_SET_HALT);
    assert_eq!(m.sp_status() & 1, 1);
    m.write_cp0(4, SP_CLR_HALT | SP_SET_HALT);
    assert_eq!(m.sp_status() & 1, 1);

    // INTR conflicting pair is a no-op from both None, Clear, and Set states.
    m.write_cp0(4, SP_CLR_INTR | SP_SET_INTR);
    assert_eq!(m.take_sp_interrupt_effect(), None);

    m.write_cp0(4, SP_CLR_INTR);
    m.write_cp0(4, SP_CLR_INTR | SP_SET_INTR);
    assert_eq!(
        m.take_sp_interrupt_effect(),
        Some(RspSpInterruptEffect::Clear)
    );

    m.write_cp0(4, SP_SET_INTR);
    m.write_cp0(4, SP_CLR_INTR | SP_SET_INTR);
    assert_eq!(
        m.take_sp_interrupt_effect(),
        Some(RspSpInterruptEffect::Set)
    );

    // Deferred signal capture also ignores conflicting SP_CLR_INTR | SP_SET_INTR.
    m.capture_signal_writes();
    assert!(!m.has_signal_writes());
    m.record_signal_write(SP_CLR_INTR | SP_SET_INTR);
    assert!(!m.has_signal_writes());
    assert!(m.take_signal_writes().is_empty());

    // Effective signal writes report true while open, after flush, and clear on take.
    m.capture_signal_writes();
    m.record_signal_write(0);
    assert!(!m.has_signal_writes());
    m.record_signal_write(1 << 17); // SP_CLR_SIG4
    assert!(m.has_signal_writes());
    m.finish_pending_events(4);
    assert!(m.has_signal_writes());
    let writes = m.take_signal_writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].command, 1 << 17);
    assert!(!m.has_signal_writes());

    // SET_INTR -> CLR_INTR -> SET_INTR sequence records the final Set effect.
    m.write_cp0(4, SP_SET_INTR);
    m.write_cp0(4, SP_CLR_INTR);
    m.write_cp0(4, SP_SET_INTR);
    assert_eq!(
        m.take_sp_interrupt_effect(),
        Some(RspSpInterruptEffect::Set)
    );
    assert_eq!(m.take_sp_interrupt_effect(), None);

    // Non-interrupt status writes leave the effect untouched.
    m.write_cp0(4, 1 << 16); // SP_SET_SIG3 only
    assert_eq!(m.take_sp_interrupt_effect(), None);
}

#[test]
fn mtc0_sp_status_ignores_a_pair_with_both_bits_set() {
    use fn64_runtime::device::{SP_STATUS_INTERRUPT_ON_BREAK, SP_STATUS_SINGLE_STEP};

    let mut rdram = vec![0u8; 16];
    let mut m = RspMachine::new(&mut rdram);
    let pairs = [
        (5, SP_STATUS_SINGLE_STEP),
        (7, SP_STATUS_INTERRUPT_ON_BREAK),
    ]
    .into_iter()
    .chain((0..8).map(|signal| (9 + 2 * signal, 1 << (7 + signal))));
    for (clear_bit, state) in pairs {
        let (clear, set) = (1 << clear_bit, 2 << clear_bit);
        for (command, expected) in [
            (set, state),
            (clear | set, state),
            (clear, 0),
            (clear | set, 0),
        ] {
            m.write_cp0(4, command);
            assert_eq!(m.sp_status() & state, expected, "command {command:#x}");
        }
    }
}

#[test]
fn dma_kick_without_address_writes_reuses_the_latched_addresses() {
    let mut rdram = vec![0u8; 0x1000];
    write_rdram_word(&mut rdram, 0x200, 0x1111_1111);
    write_rdram_word(&mut rdram, 0x208, 0x2222_2222);
    let mut m = RspMachine::new(&mut rdram);
    assert_eq!(m.write_cp0(0, 0x080), None);
    assert_eq!(m.write_cp0(1, 0x200), None);
    assert_eq!(m.write_cp0(2, 7), None);
    assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x088, 0x208));

    m.store_w(0x080, 0x3333_3333);
    assert_eq!(m.write_cp0(2, 7), None);
    assert_eq!(m.load_w(0x080), 0x1111_1111);
    assert_eq!(m.load_w(0x088), 0);
    assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x088, 0x208));

    m.store_w(0x080, 0x4444_4444);
    assert_eq!(m.write_cp0(3, 7), None);
    assert_eq!(m.write_cp0(3, 7), None);
    assert_eq!(read_rdram_word(m.rdram, 0x200), 0x4444_4444);
    assert_eq!(read_rdram_word(m.rdram, 0x208), 0x2222_2222);

    // Rewriting one address leaves the other latch as last written.
    assert_eq!(m.write_cp0(0, 0x0c0), None);
    assert_eq!(m.write_cp0(2, 7), None);
    assert_eq!(m.load_w(0x0c0), 0x4444_4444);
}

#[test]
fn imem_dma_kick_without_address_writes_reuses_the_latched_addresses() {
    let mut rdram = vec![0u8; 0x1000];
    write_rdram_word(&mut rdram, 0x200, 0x3C01_1234);
    write_rdram_word(&mut rdram, 0x208, 0x2222_2222);
    let mut m = RspMachine::new(&mut rdram);
    let mut imem = [0u8; DMEM_SIZE];
    m.write_cp0(0, 0x1020);
    m.write_cp0(1, 0x200);
    for _ in 0..2 {
        imem[0x20..0x30].fill(0xAA);
        assert_eq!(m.write_cp0(2, 7), Some(RspExitReason::SwapOverlay));
        assert!(m.pending_imem_dma_span().contains_pc(0x1020));
        m.complete_imem_dma(&mut imem);
        assert_eq!(&imem[0x20..0x24], &[0x3C, 0x01, 0x12, 0x34]);
        assert_eq!(&imem[0x28..0x30], &[0xAA; 8]);
        assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x1028, 0x208));
    }
    for _ in 0..2 {
        assert_eq!(m.write_cp0(3, 7), Some(RspExitReason::ImemDmaWrite));
        m.complete_imem_dma_write(&imem);
        assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x1028, 0x208));
    }
    assert_eq!(read_rdram_word(m.rdram, 0x208), 0x2222_2222);
}

#[test]
fn dma_address_writes_stay_hidden_from_readback_until_the_kick() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.write_cp0(0, 0x080);
    m.write_cp0(1, 0x200);
    m.write_cp0(2, 7);
    m.write_cp0(0, 0x103);
    m.write_cp0(1, 0xFF00_0405);
    assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x088, 0x208));
    m.write_cp0(2, 7);
    assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x108, 0x408));
}

#[test]
fn dma_ignores_the_low_three_skip_bits() {
    // Two 8-byte rows, skip field 0xF: the hardware stride is 8 + 8.
    let descriptor = 7 | (1 << 12) | (0xF << 20);
    let mut rdram = vec![0u8; 0x1000];
    write_rdram_word(&mut rdram, 0x100, 0x1111_1111);
    write_rdram_word(&mut rdram, 0x110, 0x2222_2222);
    let mut m = RspMachine::new(&mut rdram);
    m.write_cp0(0, 0x020);
    m.write_cp0(1, 0x100);
    assert_eq!(m.write_cp0(2, descriptor), None);
    assert_eq!(m.load_w(0x020), 0x1111_1111);
    assert_eq!(m.load_w(0x028), 0x2222_2222);

    m.write_cp0(0, 0x020);
    m.write_cp0(1, 0x200);
    assert_eq!(m.write_cp0(3, descriptor), None);
    assert_eq!(read_rdram_word(m.rdram, 0x200), 0x1111_1111);
    assert_eq!(read_rdram_word(m.rdram, 0x210), 0x2222_2222);
    assert_eq!(m.take_rdram_writes(), vec![(0x200, 0x208), (0x210, 0x218)]);
}

fn state_with_retired_and_pending_dma() -> RspMachineState {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.write_cp0(0, 0x080);
    m.write_cp0(1, 0x200);
    m.write_cp0(2, 7);
    m.write_cp0(1, 0x300);
    m.snapshot_state()
}

#[test]
fn capture_round_trips_pending_and_current_dma_addresses() {
    let state = state_with_retired_and_pending_dma();
    let wire = serde_json::to_string(&state.to_capture_v1().unwrap()).unwrap();
    let decoded = serde_json::from_str(&wire).unwrap();
    assert_eq!(RspMachineState::from_capture_v1(decoded).unwrap(), state);
}

#[test]
fn capture_without_current_dma_addresses_reads_back_the_latched_ones() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.set_dma_mem(0x080);
    m.set_dma_dram(0x200);
    let state = m.snapshot_state();
    let wire = serde_json::to_string(&state.to_capture_v1().unwrap()).unwrap();
    assert!(!wire.contains("dma_current"), "existing V1 bytes are unchanged");
    let decoded = serde_json::from_str(&wire).unwrap();
    assert_eq!(RspMachineState::from_capture_v1(decoded).unwrap(), state);
}

#[test]
fn dma_length_registers_both_read_what_the_transfer_left() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    let mut imem = [0u8; DMEM_SIZE];
    let lengths = |m: &mut RspMachine<'_>| (m.read_cp0(2), m.read_cp0(3));
    assert_eq!(lengths(&mut m), (0, 0));
    m.write_cp0(1, 0x200);
    m.write_cp0(2, 0x00f0_1003);
    assert_eq!(lengths(&mut m), (0x0080_0ff8, 0x0080_0ff8));
    assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x010, 0x218));
    m.write_cp0(3, 0x0010_0007);
    assert_eq!(lengths(&mut m), (0x0000_0ff8, 0x0000_0ff8));

    m.write_cp0(0, 0x1ff8);
    assert_eq!(m.write_cp0(2, 0x0180_000f), Some(RspExitReason::SwapOverlay));
    m.complete_imem_dma(&mut imem);
    assert_eq!(lengths(&mut m), (0x0180_0ff8, 0x0180_0ff8));
    assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x1008, 0x210));
    assert_eq!(m.write_cp0(3, 0x0280_000f), Some(RspExitReason::ImemDmaWrite));
    m.complete_imem_dma_write(&imem);
    assert_eq!(lengths(&mut m), (0x0280_0ff8, 0x0280_0ff8));
}

#[test]
fn device_overlay_installs_the_latches_and_what_reads_return() {
    let mut rdram = vec![0u8; 0x1000];
    let mut m = RspMachine::new(&mut rdram);
    m.restore_state(state_with_retired_and_pending_dma());
    let mut fabric = fn64_runtime::RspExecutionState {
        pc: 0,
        sp_status: 0,
        sp_semaphore: false,
        sp_dma_mem_addr: fn64_runtime::RspMemAddr::from_register(0x080),
        sp_dma_dram_addr: fn64_runtime::RdramAddr::from_offset(0x300),
        sp_dma_readback: fn64_runtime::SpDmaReadback {
            mem_addr: fn64_runtime::RspMemAddr::from_register(0x088),
            dram_addr: fn64_runtime::RdramAddr::from_offset(0x208),
            length: 0xff8,
        },
        dpc_start: 0,
        dpc_end: 0,
        dpc_current: 0,
        dpc_status: 0,
        dpc_clock: 0,
        dpc_busy: 0,
        dpc_pipe_busy: 0,
        dpc_tmem_busy: 0,
    };
    m.overlay_device_execution_state(fabric);
    assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x088, 0x208));

    fabric.sp_dma_dram_addr = fn64_runtime::RdramAddr::from_offset(0x400);
    m.overlay_device_execution_state(fabric);
    assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x088, 0x208));
    m.write_cp0(3, 7);
    assert_eq!((m.read_cp0(0), m.read_cp0(1)), (0x088, 0x408));
}

/// `(base, offset)` pairs whose effective addresses are -16, -8, -8 and -1.
const NEGATIVE_QUAD_ADDRESSES: [(u32, i16); 4] =
    [(0, -1), (8, -1), (0xFFFF_FFF8, 0), (0xFFFF_FFFF, 0)];

#[test]
fn lqv_at_negative_addresses_reads_the_last_dmem_row() {
    for (base, off) in NEGATIVE_QUAD_ADDRESSES {
        let row = (base & 0xF) as usize;
        for e in [0usize, 3, 8, 15] {
            let mut rdram = vec![0u8; 16];
            let mut m = RspMachine::new(&mut rdram);
            for i in 0..16u32 {
                m.dmem.write_bu(0xFF0 + i, 0x40 + i as u8);
            }
            m.vload(VLoadOp::Lqv, 3, e as u8, base, off);
            let mut expected = [0u8; 16];
            for i in 0..(16 - row).min(16 - e) {
                expected[e + i] = 0x40 + (row + i) as u8;
            }
            assert_eq!(
                vec_to_bytes(&m.ctx.rsp.regs.r[3]),
                expected,
                "base {base:#x} offset {off} e={e}"
            );
        }
    }
}

#[test]
fn sqv_at_negative_addresses_writes_the_last_dmem_row() {
    for (base, off) in NEGATIVE_QUAD_ADDRESSES {
        let row = (base & 0xF) as usize;
        for e in [0usize, 3, 8, 15] {
            let mut rdram = vec![0u8; 16];
            let mut m = RspMachine::new(&mut rdram);
            let source: [u8; 16] = core::array::from_fn(|i| 0x80 + i as u8);
            m.ctx.rsp.regs.r[4] = bytes_to_vec(&source);
            m.vstore(VStoreOp::Sqv, 4, e as u8, base, off);
            let mut expected = [0u8; DMEM_SIZE];
            for i in row..16 {
                expected[0xFF0 + i] = source[(e + i - row) & 0xF];
            }
            assert!(
                m.dmem_logical() == expected,
                "base {base:#x} offset {off} e={e}"
            );
        }
    }
}

impl RspMachine<'_> {
    // test-only helper
    fn ctc2_read_vcc(&self) -> u16 {
        self.ctx.rsp.flags.vcc
    }
}

/// A program that never looks at SP_STATUS cannot see a yield request (#1089).
#[test]
fn only_a_status_read_counts_as_a_sample() {
    let mut rdram = vec![0u8; 0x100];
    let mut m = RspMachine::new(&mut rdram);
    for register in (0..16).filter(|register| *register != 4) {
        m.read_cp0(register);
    }
    m.write_cp0(4, 1 << 12);
    assert!(!m.take_sampled_sp_status());
    m.read_cp0(4);
    let state = m.snapshot_state();
    m.restore_state(state);
    assert!(m.take_sampled_sp_status());
    assert!(!m.take_sampled_sp_status(), "a drain starts over");
}

#[test]
fn hw1_rsp_flush_discards_until_clear() {
    let mut ram = [0; 32];
    let mut m = RspMachine::new(&mut ram);
    m.write_cp0(11, 1 << 3);
    m.write_cp0(8, 8);
    m.write_cp0(9, 16);
    m.write_cp0(11, (1 << 5) | (1 << 2));
    m.write_cp0(9, 24);
    m.write_cp0(11, 1 << 4);
    assert!(m.take_dp_submissions().is_empty());
    m.write_cp0(9, 32);
    assert_eq!(m.take_dp_submissions().pop().unwrap().into_parts(),
        RspDpSubmission::from_rdram_words(24, 32, vec![0, 0]).into_parts());
}

#[test]
fn hw1_thaw_releases_at_issue_end_with_loader_offset() {
    use crate::rsp::decode::Instr;
    use crate::rsp::pipeline::{OpTiming, Slot};
    let mut ram = [0; 32];
    let mut machine = RspMachine::new(&mut ram);
    machine.set_loader_cycles(37);
    machine.write_cp0(11, 1 << 3);
    machine.write_cp0(8, 8);
    machine.write_cp0(9, 16);
    machine.issue_instruction(&OpTiming::of(&Instr::Nop), 0, Slot::Sequential);
    let thaw = OpTiming::of(&Instr::Mtc0 { rt: 2, cop0: 11 });
    machine.issue_instruction(&thaw, 4, Slot::Sequential);
    machine.write_cp0(11, 1 << 2);
    machine.issue_instruction(&OpTiming::of(&Instr::Break), 8, Slot::Sequential);
    assert_eq!(machine.take_dp_submissions()[0].release_cycle(), 39);
}
