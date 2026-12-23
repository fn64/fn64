//! The RAM write watch over real RSP microcode DMA and raw RDP renderer
//! commits, in bytes no executable bank tracks.

use super::*;
use crate::test_support::{child_test_output, marked, CHILD};

const RSP_TARGET: usize = 0x1100;
const RDP_TARGET: usize = 0x1180;
const RDP_COMMANDS: u32 = 0x100;
const CHILD_TEST: &str = "task_dispatch::tests::write_watch::rsp_and_rdp_writes_child";

/// An RSP program that DMAs eight bytes of DMEM to [`RSP_TARGET`] and stops.
fn load_dma_program() {
    let mtc0 = |rt: u32, rd: u32| (0x10 << 26) | (0x04 << 21) | (rt << 16) | (rd << 11);
    let program = [
        mtc0(0, 0), // SP_MEM_ADDR = DMEM 0
        0x2403_0000 | RSP_TARGET as u32,
        mtc0(3, 1), // SP_DRAM_ADDR
        0x2404_0007,
        mtc0(4, 3), // SP_WR_LEN
        0x0000_000d,
    ];
    let bytes: Vec<u8> = program.into_iter().flat_map(u32::to_be_bytes).collect();
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        for (bank, bytes) in [
            (fn64_runtime::RspMemoryBank::Imem, &bytes[..]),
            (fn64_runtime::RspMemoryBank::Dmem, &[0xee; 8]),
        ] {
            memory
                .write_bytes(fn64_runtime::RspMemAddr::from_parts(bank, 0), bytes)
                .unwrap();
        }
    });
    crate::pi::set_live_sp_pc(0);
}

#[test]
fn rsp_and_rdp_writes_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    crate::load_rom(Vec::new());
    let mut rdram = Vec::new();
    prepare_renderer_rdram(&mut rdram);
    fn64_runtime::RdramViewMut::from_storage(&mut rdram)
        .write_u32(RdramAddr::from_offset(RDP_COMMANDS), 0xe900_0000);
    unsafe {
        crate::recompiled::exception_forensics::arm_from_env(rdram.as_mut_ptr(), rdram.len());
    }
    let calls = Rc::new(Cell::new(0));
    set_render_backend_with_policy(
        Box::new(MutatingRawBackend {
            calls: Rc::clone(&calls),
            outcome: RawMutationOutcome::Complete,
            mutation_offset: RDP_TARGET,
        }),
        rdram.len(),
        GraphicsTaskExecutionPolicy::LleAccuracy,
    );

    load_dma_program();
    let result =
        unsafe { dispatch_lle_task(rdram.as_mut_ptr(), None, false, None, None, None, None) };
    assert!(result.pending_raw_dpc_task_batch.is_none());
    assert_eq!(rdram[RSP_TARGET..RSP_TARGET + 8], [0xee; 8]);

    unsafe {
        dispatch_raw_rdp(
            rdram.as_mut_ptr(),
            RDP_COMMANDS,
            RDP_COMMANDS + 8,
        );
    }
    assert_eq!((calls.get(), rdram[RDP_TARGET]), (1, 1));

    println!(
        "\nGUEST {:x?} time={} epoch={:?} devices={:?}",
        sha2::Sha256::digest(&rdram),
        crate::sim_time(),
        fn64_cpu_runtime::guest_write_epoch(),
        with_host(|host| host.device_fabric.snapshot()),
    );
    println!("\nRECORD {}", fn64_diag::snapshot_json());
}

#[test]
fn ram_watch_names_rsp_dma_and_rdp_writes_outside_executable_ranges() {
    let (off, _) = child_test_output(CHILD_TEST, &[]);
    assert!(!marked(&off, "RECORD ").contains("exception_forensics"));
    // The small range compares eagerly, all of RDRAM only at commits.
    for range in ["0x1000..0x1200", "0x0..0x800000"] {
        let (on, _) = child_test_output(CHILD_TEST, &[("FN64_EXC_RAM_WATCH", range)]);
        assert_eq!(marked(&off, "GUEST "), marked(&on, "GUEST "), "{range}");
        let record = marked(&on, "RECORD ");
        // The backend changed one byte of the native-order word at 0x1180.
        let rdp_at = RDP_TARGET ^ if cfg!(target_endian = "little") { 3 } else { 0 };
        let first = format!(
            r#""total":2,"first":[{{"seq":1,"guest_exceptions_before":0,"writer":"rsp_writeback","physical":"{RSP_TARGET:08x}","len":8,"first_bytes":"eeeeeeee","field":0,"thread":null}},{{"seq":2,"guest_exceptions_before":0,"writer":"rdp_write","physical":"{rdp_at:08x}","len":1,"first_bytes":"01","field":0,"thread":null}}]"#
        );
        assert!(record.contains(&first), "{range}: {record}");
    }
}
