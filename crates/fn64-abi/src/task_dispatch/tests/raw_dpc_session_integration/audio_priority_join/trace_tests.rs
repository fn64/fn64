use super::*;

use fn64_runtime::rcp_trace::{self as trace, Event};

#[test]
fn rcp_trace_links_batch_to_retirement_and_labels_rsp_dma() {
    const LIST: u32 = 0x0010_0000;
    crate::load_rom(Vec::new());
    let previous =
        fn64_cpu_runtime::set_write_observer(Some(crate::recompiled::observe_renderer_write));
    let mut rdram = rdram_with_texture_source();
    let mut words = fill_load_and_copy_texrect_words();
    words.extend_from_slice(&[0x2900_0000, 0]);
    let cmd = words_to_be_bytes(&words);
    fn64_runtime::RdramViewMut::from_storage(&mut rdram)
        .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(LIST), &cmd);
    let end = LIST + cmd.len() as u32;
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let memory = host.device_fabric.rsp_memory_mut();
        let lui = |rt: u32, imm: u32| (0x0f << 26) | (rt << 16) | (imm & 0xffff);
        let ori =
            |rt: u32, rs: u32, imm: u32| (0x0d << 26) | (rs << 21) | (rt << 16) | (imm & 0xffff);
        write_imem_program(
            memory,
            &[
                addiu_zero(2, 0x5000),
                mtc0(2, 1),
                mtc0(0, 0),
                addiu_zero(3, 7),
                mtc0(3, 3),
                addiu_zero(3, 0b01),
                mtc0(3, 11),
                lui(2, LIST >> 16),
                ori(2, 2, LIST & 0xffff),
                mtc0(2, 8),
                lui(4, end >> 16),
                ori(4, 4, end & 0xffff),
                mtc0(4, 9),
                0x0000_000d,
            ],
        );
    });
    let before = rdram[0x4000..0x4100].to_vec();
    trace::start(65_536, 0..0x80_0000, crate::sim_time());
    let parked = dispatch_and_park_gated_task(&mut rdram, &gate, SP_RSP_CYCLES);
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);
    crate::advance_virtual_time(parked.deadline);
    let history = trace::finish().unwrap();
    fn64_cpu_runtime::set_write_observer(previous);
    teardown_gated();
    assert_ne!(before, rdram[0x4000..0x4100]);
    assert!(history.records.iter().any(|r| matches!(
        r.event,
        Event::Write {
            source: "rsp",
            offset: 0x5000,
            len: 8
        }
    )));
    let mut batch = None;
    let mut retire = None;
    for r in history.records {
        match r.event {
            Event::Batch {
                token,
                latency,
                deadline,
                ..
            } => {
                assert_eq!(deadline, parked.deadline);
                assert_eq!(latency, parked.deadline - parked.handoff_at);
                assert!(batch.replace(token).is_none());
            }
            Event::Retire { token, deadline } => {
                assert_eq!(deadline, parked.deadline);
                assert!(retire.replace(token).is_none());
            }
            _ => {}
        }
    }
    assert_eq!(batch.unwrap(), retire.unwrap());
}

fn signal_run(task: bool, poll: bool) -> Vec<fn64_runtime::rcp_trace::Record> {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let mut program = vec![];
    if poll {
        program.extend([0x4005_2000, 0x30a5_0080, 0x10a0_fffd, 0]);
    }
    // SET_SIG1 plus CLR_BROKE distinguishes the raw write from deferred signals.
    program.extend([addiu_zero(2, 0x1004), mtc0(2, 4), 0, 0, 0x0000_000d]);
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        write_imem_program(host.device_fabric.rsp_memory_mut(), &program);
    });
    crate::pi::set_live_sp_pc(0);
    trace::start(65_536, 0..0, crate::sim_time());
    if task {
        let addr = RdramAddr::from_offset(0x40);
        install_running_task_lineage(addr, RspTaskAdmissionGeneration::first());
        let _ = unsafe {
            dispatch_lle_task(
                rdram.as_mut_ptr(),
                Some(addr),
                false,
                None,
                None,
                None,
                None,
            )
        };
    } else {
        unsafe { dispatch_raw_rsp_start(rdram.as_mut_ptr(), 0) };
        if poll {
            assert!(lle_poll_pending());
            assert!(crate::pi::write_live_device_mmio(
                0xA404_0010,
                fn64_runtime::SP_SET_YIELD
            ));
            crate::advance_virtual_time(crate::sim_time() + 1);
            assert!(!lle_poll_pending());
        }

        crate::advance_virtual_time(crate::sim_time() + 100_000);
    }
    let records = trace::finish().unwrap().records.into_iter().collect();
    teardown();
    records
}

fn assert_signal(task: bool, poll: bool) {
    let records = signal_run(task, poll);
    let writes: Vec<_> = records
        .iter()
        .filter_map(|r| match r.event {
            Event::SignalWrite { command, cycle } => Some((command, cycle)),
            _ => None,
        })
        .collect();
    let segments: Vec<_> = records
        .iter()
        .filter_map(|r| match r.event {
            Event::SegmentEnd { suspended, .. } => Some(suspended),
            _ => None,
        })
        .collect();
    assert_eq!(segments, if poll { vec![true, false] } else { vec![false] });
    assert_eq!(writes, [(0x1004, if poll { 8 } else { 2 })]);
}

#[test]
fn rcp_trace_shim_signal() {
    assert_signal(true, false)
}

#[test]
fn rcp_trace_resumed_signal() {
    assert_signal(false, true)
}

#[test]
fn rcp_trace_raw_signal() {
    assert_signal(false, false)
}
