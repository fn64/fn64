
use crate::boot::{
    BootCicIdentity, BootContext, BootCop0Context, BootRegion, BootTvStandard, Sha256Digest,
    BOOT_CONTEXT_SCHEMA_V1,
};

use super::{
    resolve_host_function, set_host_lookup, set_unsupported_observer, trap_unsupported,
    DataAccessError, DataAccessKind, GuestReadEvent, GuestWriteEvent, HostFunctionCatalogErrorV1,
    HostFunctionCatalogV1, InstructionTranslationDiagnosticErrorV1, Rdram, RecompContext,
    RecompFunc, Tlb, TlbEntryRaw, TlbFault, TlbFaultKind, TranslatedDataAddress,
    TranslatedInstructionAddress, WriterChannel, RDRAM_LEN,
};

type RdramOperation = for<'a> fn(&mut Rdram<'a>);

thread_local! {
    static OBSERVED_WRITES: std::cell::RefCell<Vec<GuestWriteEvent>> = const {
        std::cell::RefCell::new(Vec::new())
    };
    static OBSERVED_READS: std::cell::RefCell<Vec<GuestReadEvent>> = const {
        std::cell::RefCell::new(Vec::new())
    };
    static MMIO_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static MMIO_WRITES: std::cell::RefCell<Vec<(u64, u32)>> = const {
        std::cell::RefCell::new(Vec::new())
    };
    static UNSUPPORTED_CONTEXTS: std::cell::RefCell<Vec<String>> = const {
        std::cell::RefCell::new(Vec::new())
    };
    static MMIO_READ_ADDRESSES: std::cell::RefCell<Vec<u64>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}

fn observe_write(event: GuestWriteEvent) {
    OBSERVED_WRITES.with(|writes| writes.borrow_mut().push(event));
}

fn observe_read(event: GuestReadEvent) {
    OBSERVED_READS.with(|reads| reads.borrow_mut().push(event));
}

fn consume_mmio(vaddr: u64, value: u32) -> bool {
    MMIO_CALLS.with(|calls| calls.set(calls.get() + 1));
    MMIO_WRITES.with(|writes| writes.borrow_mut().push((vaddr, value)));
    true
}

fn read_mmio(_vaddr: u64) -> Option<u32> {
    MMIO_CALLS.with(|calls| calls.set(calls.get() + 1));
    Some(0)
}

fn read_pattern_mmio(_vaddr: u64) -> Option<u32> {
    MMIO_CALLS.with(|calls| calls.set(calls.get() + 1));
    Some(0x81a2_c3e4)
}

fn read_recorded_pattern_mmio(vaddr: u64) -> Option<u32> {
    MMIO_READ_ADDRESSES.with(|reads| reads.borrow_mut().push(vaddr));
    Some(0x81a2_c3e4)
}

fn observe_unsupported(context: &str) {
    UNSUPPORTED_CONTEXTS.with(|contexts| contexts.borrow_mut().push(context.to_owned()));
}

fn first_host(_ctx: &mut RecompContext, _mem: &mut Rdram<'_>) {}

fn second_host(_ctx: &mut RecompContext, _mem: &mut Rdram<'_>) {}

fn legacy_host_lookup(target: u32) -> Option<RecompFunc> {
    (target == 0x8000_3000).then_some(second_host)
}

fn context_from_evidence_for_test(
    snapshot: &super::RecompContextEvidenceSnapshotV1,
) -> RecompContext {
    RecompContext {
        r: snapshot.gprs,
        hi: snapshot.hi,
        lo: snapshot.lo,
        fpr: super::FprFile {
            fgr: snapshot.physical_fgrs,
        },
        fpu_cond: snapshot.fpu_cond,
        fcsr: snapshot.fcsr,
        diagnostic_prior_fcsr: 0,
        rn_finite_fast_selected: false,
        rn_finite_fast_active: false,
        #[cfg(feature = "cop1-fast-receipt")]
        rn_finite_fast_seen: 0,
        #[cfg(feature = "cop1-fast-receipt")]
        rn_finite_fallback_seen: 0,
        ll_bit: snapshot.ll_bit,
        cop0_count: snapshot.cop0_count,
        // The executor supplies clock phase at the boundary, outside CPU evidence.
        cop0_count_phase: 0,
        cop0_compare: snapshot.cop0_compare,
        cop0_count_write: snapshot.cop0_count_write,
        cop0_count_write_anchor: None,
        cop0_compare_write: snapshot
            .cop0_compare_write
            .map(super::PendingCompareWrite::at_boundary),
        cop0_cond: snapshot.cop0_cond,
        cop0_status: snapshot.cop0_status,
        cop0_cause: snapshot.cop0_cause,
        cop0_epc: snapshot.cop0_epc,
        cop0_error_epc: snapshot.cop0_error_epc,
        cop0_badvaddr: snapshot.cop0_badvaddr,
        cop0_context: snapshot.cop0_context,
        cop0_xcontext: snapshot.cop0_xcontext,
        cop0_index: snapshot.cop0_index,
        tlb_entries: Tlb::from(snapshot.tlb_entries),
        cop0_entry_lo0: snapshot.cop0_entry_lo0,
        cop0_entry_lo1: snapshot.cop0_entry_lo1,
        cop0_page_mask: snapshot.cop0_page_mask,
        cop0_wired: snapshot.cop0_wired,
        cop0_entry_hi: snapshot.cop0_entry_hi,
        cop0_random_phase: snapshot.cop0_random_phase.into(),
        cop0_watch_lo: snapshot.cop0_watch_lo,
        cop0_watch_hi: snapshot.cop0_watch_hi,
        cop0_config: super::Vr4300ConfigReg::from_raw(snapshot.cop0_config),
        cop0_tag_lo: snapshot.cop0_tag_lo,
        cop0_ll_addr: snapshot.cop0_ll_addr,
        cop0_perr: snapshot.cop0_perr,
        cop0_write_latch: snapshot.cop0_write_latch,
        cop2_latch: snapshot.cop2_latch,
        wide_pc: snapshot.wide_pc.and_then(crate::WidePc::new),
        os_interrupt_mask: snapshot.os_interrupt_mask,
        thread_return_pc: snapshot.thread_return_pc.and_then(core::num::NonZeroU32::new),
        indirect_transfers: Default::default(),
        provenance: Default::default(),
        function_exception: None,
    }
}

#[test]
fn recomp_context_evidence_v1_round_trips_and_detects_each_owned_field() {
    let mut context = RecompContext::new();
    context.r = std::array::from_fn(|index| index as u64 * 0x101 + 7);
    context.r[0] = 0;
    context.hi = 0x0102_0304_0506_0708;
    context.lo = 0x1112_1314_1516_1718;
    context.fpr.fgr =
        std::array::from_fn(|index| 0x8000_0000_0000_0000u64 | (index as u64 * 0x0101_0101));
    context.fpu_cond = true;
    context.fcsr = 0x0102_0304;
    context.ll_bit = true;
    context.cop0_count = 0x1111_1111;
    context.cop0_compare = 0x2222_2222;
    context.cop0_count_write = Some(0x3333_3333);
    context.cop0_compare_write = Some(super::PendingCompareWrite::at_boundary(0x4444_4444));
    context.cop0_cond = true;
    context.cop0_status = 0x5555_5555;
    context.cop0_cause = 0x6666_6666;
    context.cop0_epc = 0x7070_7070_7777_7777;
    context.cop0_error_epc = 0x8080_8080_8888_8888;
    context.cop0_badvaddr = 0x9999_9999_aaaa_aaaa;
    context.cop0_context = 0xb0b0_b0b0_bbbb_bbbb;
    context.cop0_xcontext = 0xcccc_cccc_dddd_dddd;
    context.cop0_index = 17;
    context.tlb_entries.replace(std::array::from_fn(|index| TlbEntryRaw {
        page_mask: index as u32 * 0x2000,
        entry_hi: 0x1000_0000_0000_0000 | index as u64,
        entry_lo0: 0x2000_0000 | index as u32,
        entry_lo1: 0x3000_0000 | index as u32,
    }));
    context.cop0_entry_lo0 = 0xdddd_dddd;
    context.cop0_entry_lo1 = 0xeeee_eeee;
    context.cop0_page_mask = 0x01ff_e000;
    context.cop0_wired = 11;
    context.cop0_entry_hi = 0xffff_ffff_0123_4567;
    context.cop0_random_phase = 9;
    context.cop0_watch_lo = 0x1234_5678;
    context.cop0_watch_hi = 0x9abc_def0;
    context.write_cop0(16, 0x0f00_8003);
    context.cop0_tag_lo = 0x55aa_1234;
    context.cop0_ll_addr = 0x0246_8ace;
    context.cop0_perr = 0x5a;
    context.cop0_write_latch = 0x1357_9bdf_0246_8ace;
    context.cop2_latch = 0x2468_ace0_1357_9bdf;
    context.wide_pc = crate::WidePc::new(0xc000_0abc_0ea0_0000);
    context.os_interrupt_mask = 0x1357_9bdf;
    context.set_thread_return_pc(Some(0xffff_fffc));

    let baseline = context.evidence_snapshot_v1();
    let restored = context_from_evidence_for_test(&baseline);
    assert_eq!(restored.evidence_snapshot_v1(), baseline);
    let mut restored = RecompContext::new();
    restored.restore_evidence_snapshot_v1(&baseline);
    assert_eq!(restored.evidence_snapshot_v1(), baseline);

    macro_rules! changed {
        ($change:expr) => {{
            let mut candidate = baseline.clone();
            $change(&mut candidate);
            assert_ne!(candidate, baseline);
        }};
    }
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.gprs[1] ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.hi ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.lo ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.physical_fgrs[31] ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.fpu_cond = !s.fpu_cond);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.fcsr ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.ll_bit = false);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_count ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_compare ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_count_write = None);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_compare_write = None);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_cond = !s.cop0_cond);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_status ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_cause ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_epc ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_error_epc ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_badvaddr ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_context ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_xcontext ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_index ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.tlb_entries[31].page_mask ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.tlb_entries[31].entry_hi ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.tlb_entries[31].entry_lo0 ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.tlb_entries[31].entry_lo1 ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_entry_lo0 ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_entry_lo1 ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_page_mask ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_wired ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_entry_hi ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_random_phase ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_watch_lo ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_watch_hi ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_config ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_tag_lo ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_ll_addr ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_perr ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop0_write_latch ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.cop2_latch ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.wide_pc = None);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.os_interrupt_mask ^= 1);
    changed!(|s: &mut super::RecompContextEvidenceSnapshotV1| s.thread_return_pc = None);

    context.record_indirect_transfer(1, 2, 3, 4, Some(5));
    assert_eq!(context.evidence_snapshot_v1(), baseline);
}

#[test]
fn host_function_catalog_canonicalizes_and_resolves_exact_targets() {
    let catalog =
        HostFunctionCatalogV1::new(vec![(0x8000_2000, second_host), (0x8000_1000, first_host)])
            .unwrap();

    assert_eq!(catalog.target_pcs(), &[0x8000_1000, 0x8000_2000]);
    assert_eq!(catalog.len(), 2);
    assert!(!catalog.is_empty());
    assert!(std::ptr::fn_addr_eq(
        catalog.resolve(0x8000_1000).unwrap(),
        first_host as RecompFunc
    ));
    assert!(std::ptr::fn_addr_eq(
        catalog.resolve(0x8000_2000).unwrap(),
        second_host as RecompFunc
    ));
    assert!(catalog.resolve(0x8000_1004).is_none());
}

#[test]
fn host_function_catalog_rejects_misaligned_and_duplicate_targets() {
    assert!(matches!(
        HostFunctionCatalogV1::new(vec![(0x8000_1002, first_host)]),
        Err(HostFunctionCatalogErrorV1::MisalignedTarget {
            target: 0x8000_1002
        })
    ));
    assert!(matches!(
        HostFunctionCatalogV1::new(vec![(0x8000_1000, first_host), (0x8000_1000, second_host),]),
        Err(HostFunctionCatalogErrorV1::DuplicateTarget {
            target: 0x8000_1000
        })
    ));
}

#[test]
fn empty_host_function_catalog_is_an_exact_empty_inventory() {
    let catalog = HostFunctionCatalogV1::new(Vec::new()).unwrap();
    assert!(catalog.is_empty());
    assert_eq!(catalog.len(), 0);
    assert!(catalog.target_pcs().is_empty());
    assert!(catalog.resolve(0x8000_1000).is_none());
}

#[test]
fn host_function_catalog_does_not_install_or_replace_legacy_lookup() {
    let previous = set_host_lookup(Some(legacy_host_lookup));
    let catalog = HostFunctionCatalogV1::new(vec![(0x8000_1000, first_host)]).unwrap();

    assert!(catalog.resolve(0x8000_3000).is_none());
    assert!(std::ptr::fn_addr_eq(
        resolve_host_function(0x8000_3000).unwrap(),
        second_host as RecompFunc
    ));
    set_host_lookup(previous);
}

#[test]
fn boot_context_restores_gpr_hilo_and_modeled_cp0_state() {
    let mut gprs = [0u64; 32];
    gprs[20] = 0xffff_ffff_cafe_babe;
    gprs[29] = 0xffff_ffff_a400_1ff0;
    let mut cp0 = [0u64; 32];
    cp0[0] = 7;
    cp0[1] = 19;
    cp0[4] = 0x1234_5678;
    cp0[6] = 4;
    cp0[8] = 0xaaaa_bbbb_cccc_dddd;
    cp0[9] = 0x0102_0304;
    cp0[10] = 0xeeee_ffff_0102_0304;
    cp0[11] = 0x0506_0708;
    cp0[12] = 0x3404_0000;
    cp0[13] = 0x0000_0300;
    cp0[14] = 0x8000_1234;
    cp0[17] = 0x0246_8ace;
    cp0[20] = 0x1111_2222_3333_4444;
    cp0[26] = 0x5a;
    cp0[30] = 0xbfc0_0200;
    let boot = BootContext {
        schema: BOOT_CONTEXT_SCHEMA_V1.to_string(),
        producer: "synthetic debugger".to_string(),
        normalized_rom_sha256: Sha256Digest::from_bytes([0x11; 32]),
        cic: BootCicIdentity {
            ipl3_sha256: Sha256Digest::from_bytes([0x22; 32]),
        },
        region: BootRegion {
            destination_code: b'E',
            tv_standard: BootTvStandard::Ntsc,
        },
        entry_pc: 0x8000_0400,
        gprs,
        hi: 0x1234,
        lo: 0x5678,
        cp0: BootCop0Context { registers: cp0 },
    };

    let mut ctx = RecompContext::new();
    ctx.restore_boot_context(&boot).unwrap();

    assert_eq!(ctx.gprs(), gprs);
    assert_eq!(ctx.hi, 0x1234);
    assert_eq!(ctx.lo, 0x5678);
    assert_eq!(ctx.cop0_random(), 19);
    assert_eq!(ctx.cop0_index, 7);
    assert_eq!(ctx.cop0_context, 0x1234_5678);
    assert_eq!(ctx.cop0_badvaddr, 0xaaaa_bbbb_cccc_dddd);
    assert_eq!(ctx.cop0_count, 0x0102_0304);
    assert_eq!(ctx.cop0_entry_hi, 0xeeee_ffff_0102_0304);
    assert_eq!(ctx.cop0_compare, 0x0506_0708);
    assert_eq!(ctx.cop0_status, 0x3404_0000);
    assert_eq!(ctx.cop0_cause, 0x0000_0300);
    assert_eq!(ctx.cop0_xcontext, 0x1111_2222_3333_4444);
    assert_eq!(ctx.cop0_epc, 0xffff_ffff_8000_1234);
    assert_eq!(ctx.read_cop0_64(17), 0x0246_8ace);
    assert_eq!(ctx.read_cop0_64(26), 0x5a);
    assert_eq!(ctx.cop0_error_epc, 0xffff_ffff_bfc0_0200);
    assert!(ctx.cop0_cond);
    assert!(ctx.boot_context_state_mismatches(&boot).unwrap().is_empty());

    ctx.set_r(20, 0);
    assert_eq!(
        ctx.boot_context_state_mismatches(&boot).unwrap(),
        vec![crate::boot::BootContextStateMismatch {
            field: crate::boot::BootContextStateField::Gpr(20),
            expected: 0xffff_ffff_cafe_babe,
            actual: 0,
        }]
    );
}

#[test]
fn unsupported_observer_runs_before_the_named_panic() {
    UNSUPPORTED_CONTEXTS.with(|contexts| contexts.borrow_mut().clear());
    let previous = set_unsupported_observer(Some(observe_unsupported));
    let panic = std::panic::catch_unwind(|| trap_unsupported("unsupported COP0 register 7"));
    set_unsupported_observer(previous);

    assert!(panic.is_err());
    UNSUPPORTED_CONTEXTS.with(|contexts| {
        assert_eq!(
            contexts.borrow().as_slice(),
            ["unsupported COP0 register 7"]
        );
    });
}

#[test]
fn exception_return_prefers_error_epc_and_preserves_exl_under_erl() {
    let mut ctx = RecompContext::new();
    ctx.cop0_status = (1 << 1) | (1 << 2);
    ctx.cop0_epc = 0xffff_ffff_8000_1000;
    ctx.cop0_error_epc = 0xffff_ffff_BFC0_0200;
    ctx.load_linked(0xffff_ffff_8000_0040);

    assert_eq!(ctx.exception_return_pc(), 0xBFC0_0200);
    assert_eq!(ctx.cop0_status & (1 << 2), 0);
    assert_ne!(ctx.cop0_status & (1 << 1), 0);
    assert!(!ctx.ll_bit());
}

#[test]
fn cop0_status_and_software_interrupt_writes_preserve_hardware_pending() {
    let mut ctx = RecompContext::new();
    ctx.write_cop0(12, 0x3400_FF01);
    assert_eq!(ctx.read_cop0(12), 0x3400_FF01);

    ctx.cop0_cause = (1 << 10) | (9 << 2) | (1 << 31);
    ctx.write_cop0(13, 0b10 << 8);
    assert_eq!(ctx.cop0_cause & (0b11 << 8), 0b10 << 8);
    assert_ne!(ctx.cop0_cause & (1 << 10), 0);
    assert_eq!((ctx.cop0_cause >> 2) & 0x1F, 9);
    assert_ne!(ctx.cop0_cause & (1 << 31), 0);
}

#[test]
fn cop0_timing_writes_retain_same_value_compare_acknowledgements() {
    let mut ctx = RecompContext::new();
    ctx.synchronize_cop0_timing(7, 0, 9);
    ctx.cop0_cause = 1 << 15;
    ctx.write_cop0(9, 7);
    ctx.write_cop0(11, 9);

    assert_eq!(ctx.cop0_cause & (1 << 15), 0);
    let compare = |value, cycles| Some(super::CompareWrite { value, cycles });
    assert_eq!(ctx.take_cop0_timing_writes(), (Some(7), compare(9, 0)));
    assert_eq!(ctx.take_cop0_timing_writes(), (None, None));

    // Only a Compare write carries its place in the slice, stalls included.
    crate::take_mmio_stall_cycles();
    crate::charge_mmio_stall_cycles(5);
    ctx.write_cop0_64_interior(9, 7, 20);
    ctx.write_cop0_64_interior(11, 0xffff_ffff_8000_0009, 21);
    assert_eq!(ctx.read_cop0(11), 0x8000_0009);
    assert_eq!(
        ctx.take_cop0_timing_writes(),
        (Some(7), compare(0x8000_0009, 26))
    );
    crate::take_mmio_stall_cycles();

    // Behind earlier turns, Compare includes turn_base so it shares the same
    // slice-relative timeline as interior Count reads (whether or not the
    // slice also writes Count).
    super::with_mmio_turn(40, || {
        ctx.write_cop0_64_interior(11, 105, 20);
    });
    assert_eq!(
        ctx.take_cop0_timing_writes_with_cycles(),
        (None, compare(105, 60))
    );

    super::with_mmio_turn(40, || {
        ctx.write_cop0_64_interior(9, 100, 1);
    });
    super::with_mmio_turn(42, || {
        ctx.write_cop0_64_interior(11, 105, 20);
    });
    assert_eq!(
        ctx.take_cop0_timing_writes_with_cycles(),
        (compare(100, 42), compare(105, 62))
    );

    super::with_mmio_turn(1000, || {
        ctx.write_cop0_64_interior(11, 300, 1);
    });
    super::with_mmio_turn(1002, || {
        ctx.write_cop0_64_interior(9, 9000, 0);
    });
    assert_eq!(
        ctx.take_cop0_timing_writes_with_cycles(),
        (compare(9000, 1003), compare(300, 1001))
    );

    // Native block-clock Count write followed by a post-write interlock/cold
    // line and a Compare write in the same turn: settle applies only pre-write
    // CPU stalls to Count (and keeps same-turn post-Count Compare aligned).
    crate::take_mmio_stall_cycles();
    super::with_mmio_turn(200, || {
        ctx.write_cop0_count_native(100, 1, 49);
        ctx.write_cop0_64_interior(11, 105, 22);
        crate::charge_cpu_stall_cycles(151);
    });
    ctx.settle_count_write_turn();
    assert_eq!(
        ctx.take_cop0_timing_writes_with_cycles(),
        (compare(100, 251), compare(105, 271))
    );
    crate::take_mmio_stall_cycles();
}

#[test]
fn interior_count_reads_include_the_live_half_rate_phase() {
    let mut ctx = RecompContext::new();

    ctx.synchronize_cop0_timing(7, 0, 9);
    assert_eq!(ctx.read_cop0_count_interior(0), 7);
    assert_eq!(ctx.read_cop0_count_interior(1), 7);
    assert_eq!(ctx.read_cop0_count_interior(2), 8);

    ctx.synchronize_cop0_timing(7, 1, 9);
    assert_eq!(ctx.read_cop0_count_interior(0), 7);
    assert_eq!(ctx.read_cop0_count_interior(1), 8);
    assert_eq!(ctx.read_cop0_count_interior(2), 8);
}

#[test]
fn interior_count_reads_include_uncharged_device_stalls() {
    let mut ctx = RecompContext::new();
    ctx.synchronize_cop0_timing(100, 0, 0);

    // Four retired instructions plus a six-cycle RCP register read: ten
    // CPU cycles, five Count ticks.
    crate::charge_mmio_stall_cycles(6);
    assert_eq!(ctx.read_cop0_count_interior(4), 105);
    assert_eq!(crate::take_mmio_stall_cycles(), 6);
    assert_eq!(ctx.read_cop0_count_interior(4), 102);
}

#[test]
#[should_panic(expected = "CP0 Count half-rate phase must be zero or one")]
fn cop0_timing_sync_rejects_an_invalid_half_rate_phase() {
    let mut ctx = RecompContext::new();
    ctx.synchronize_cop0_timing(0, 2, 0);
}

#[test]
fn rdram_write_observer_runs_after_committed_logical_ranges() {
    OBSERVED_WRITES.with(|writes| writes.borrow_mut().clear());
    let previous = super::set_write_observer(Some(observe_write));
    let mut bytes = [0u8; 16];
    let mut mem = Rdram::new(&mut bytes);

    mem.store_w(0xFFFF_FFFF_8000_0000, 0x1122_3344);
    mem.store_h(0xFFFF_FFFF_8000_0004, 0x5566);
    mem.store_h(0xFFFF_FFFF_8000_0004, 0x5566);
    mem.store_b(0xFFFF_FFFF_8000_0006, 0x77);
    mem.store_d(0xFFFF_FFFF_A000_0008, 0x8899_aabb_ccdd_eeff);

    assert_eq!(mem.load_w(0xFFFF_FFFF_8000_0000) as u32, 0x1122_3344);
    assert_eq!(mem.load_hu(0xFFFF_FFFF_8000_0004), 0x5566);
    assert_eq!(mem.load_bu(0xFFFF_FFFF_8000_0006), 0x77);
    assert_eq!(mem.load_d(0xFFFF_FFFF_8000_0008), 0x8899_aabb_ccdd_eeff);
    assert_eq!(
        OBSERVED_WRITES.with(|writes| writes.borrow().clone()),
        vec![
            GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: 0,
                len: 4,
            },
            GuestWriteEvent::NonRdpWrite16 {
                channel: WriterChannel::CpuInstructionStore,
                logical_offset: 4,
                value: 0x5566,
            },
            GuestWriteEvent::NonRdpWrite16 {
                channel: WriterChannel::CpuInstructionStore,
                logical_offset: 4,
                value: 0x5566,
            },
            GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: 6,
                len: 1,
            },
            GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: 8,
                len: 8,
            },
        ]
    );
    super::set_write_observer(previous);
}

#[test]
fn translated_rdram_read_observer_covers_every_ordinary_load() {
    OBSERVED_READS.with(|reads| reads.borrow_mut().clear());
    let previous = super::set_read_observer(Some(observe_read));
    let mut bytes = [0u8; 64];
    let mem = Rdram::new(&mut bytes);
    let ctx = RecompContext::new();
    let base = 0xffff_ffff_8000_0000;

    assert!(mem.try_load_w_translated(&ctx, base).is_ok());
    assert!(mem.try_load_h_translated(&ctx, base + 4).is_ok());
    assert!(mem.try_load_hu_translated(&ctx, base + 6).is_ok());
    assert!(mem.try_load_b_translated(&ctx, base + 8).is_ok());
    assert!(mem.try_load_bu_translated(&ctx, base + 9).is_ok());
    assert!(mem.try_load_d_translated(&ctx, base + 16).is_ok());
    super::set_read_observer(previous);

    assert_eq!(
        OBSERVED_READS.with(|reads| reads.borrow().clone()),
        vec![
            GuestReadEvent {
                physical_offset: 0,
                len: 4,
            },
            GuestReadEvent {
                physical_offset: 4,
                len: 2,
            },
            GuestReadEvent {
                physical_offset: 6,
                len: 2,
            },
            GuestReadEvent {
                physical_offset: 8,
                len: 1,
            },
            GuestReadEvent {
                physical_offset: 9,
                len: 1,
            },
            GuestReadEvent {
                physical_offset: 16,
                len: 8,
            },
        ]
    );
}

#[test]
fn translated_rdram_read_observer_reports_tlb_mapped_physical_offset() {
    OBSERVED_READS.with(|reads| reads.borrow_mut().clear());
    let previous = super::set_read_observer(Some(observe_read));
    let mut bytes = [0u8; 0x2000];
    let mem = Rdram::new(&mut bytes);
    let mut ctx = RecompContext::new();
    ctx.tlb_entries.write(
        0,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: 0x0040_0000,
            entry_lo0: (1 << 6) | 0b111,
            entry_lo1: 0b111,
        },
    );

    assert!(mem.try_load_w_translated(&ctx, 0x0040_0020).is_ok());
    super::set_read_observer(previous);

    assert_eq!(
        OBSERVED_READS.with(|reads| reads.borrow().clone()),
        vec![GuestReadEvent {
            physical_offset: 0x1020,
            len: 4,
        }]
    );
}

#[test]
fn translated_rdram_read_observer_unaligned_loads_cover_aligned_backing_ranges() {
    OBSERVED_READS.with(|reads| reads.borrow_mut().clear());
    let previous = super::set_read_observer(Some(observe_read));
    let mut bytes = [0u8; 32];
    let mem = Rdram::new(&mut bytes);
    let ctx = RecompContext::new();
    let base = 0xffff_ffff_a000_0000;

    assert!(mem.try_load_wl_translated(&ctx, 0, base + 1).is_ok());
    assert!(mem.try_load_wr_translated(&ctx, 0, base + 2).is_ok());
    assert!(mem.try_load_dl_translated(&ctx, 0, base + 11).is_ok());
    assert!(mem.try_load_dr_translated(&ctx, 0, base + 14).is_ok());
    super::set_read_observer(previous);

    assert_eq!(
        OBSERVED_READS.with(|reads| reads.borrow().clone()),
        vec![
            GuestReadEvent {
                physical_offset: 0,
                len: 4,
            },
            GuestReadEvent {
                physical_offset: 0,
                len: 4,
            },
            GuestReadEvent {
                physical_offset: 8,
                len: 8,
            },
            GuestReadEvent {
                physical_offset: 8,
                len: 8,
            },
        ]
    );
}

#[test]
fn translated_rdram_read_observer_ignores_failed_loads_and_host_snapshots() {
    OBSERVED_READS.with(|reads| reads.borrow_mut().clear());
    let previous = super::set_read_observer(Some(observe_read));
    let mut bytes = [0u8; 16];
    let mem = Rdram::new(&mut bytes);
    let ctx = RecompContext::new();

    assert!(mem.try_load_w_translated(&ctx, 0x0040_0000).is_err());
    assert!(mem
        .try_load_w_translated(&ctx, 0xffff_ffff_8000_0040)
        .is_err());
    assert_eq!(mem.copy_physical_bytes(0, 4), vec![0; 4]);
    super::set_read_observer(previous);

    assert!(OBSERVED_READS.with(|reads| reads.borrow().is_empty()));
}

#[test]
fn external_write_gateways_attribute_the_exact_fixed_denominator() {
    let gateways: [(WriterChannel, fn(u32, u32)); 8] = [
        (
            WriterChannel::CpuInstructionStore,
            super::notify_cpu_instruction_store,
        ),
        (WriterChannel::PiDma, super::notify_pi_dma_write),
        (WriterChannel::SiDma, super::notify_si_dma_write),
        (WriterChannel::SpDma, super::notify_sp_dma_write),
        (
            WriterChannel::RspExecutionOrHleWriteback,
            super::notify_rsp_execution_or_hle_writeback,
        ),
        (WriterChannel::RdpRenderer, super::notify_rdp_renderer_write),
        (WriterChannel::HostAbi, super::notify_host_abi_write),
        (
            WriterChannel::BootstrapOrImport,
            super::notify_bootstrap_or_import_write,
        ),
    ];
    OBSERVED_WRITES.with(|writes| writes.borrow_mut().clear());
    let previous = super::set_write_observer(Some(observe_write));

    for (index, (channel, gateway)) in gateways.iter().enumerate() {
        let before = super::GuestWriteMark::now();
        let mut turn = before;
        gateway(0x1000 + index as u32 * 4, 4);
        assert_ne!(before, super::GuestWriteMark::now(), "{channel:?}");
        assert!(turn.renew(0x1000..0x1020), "{channel:?}");
        assert!(!turn.renew(0x1000..0x1020), "{channel:?}");
    }
    // Preserve the existing zero-length notification behavior: it is not
    // a byte-producing event and therefore enters neither observer.
    super::notify_host_abi_write(0x2000, 0);

    let observed = OBSERVED_WRITES.with(|writes| writes.borrow().clone());
    assert_eq!(observed.len(), gateways.len());
    for (index, (event, (expected_channel, _))) in observed.iter().zip(gateways).enumerate() {
        assert_eq!(event.channel(), expected_channel);
        assert_eq!(event.range(), (0x1000 + index as u32 * 4, 4));
    }
    super::set_write_observer(previous);
}

#[test]
fn write_events_canonicalize_cached_and_uncached_rdram_aliases() {
    assert_eq!(
        Rdram::physical_rdram_offset(0xffff_ffff_8000_1234),
        Some(0x1234)
    );
    assert_eq!(
        Rdram::physical_rdram_offset(0xffff_ffff_a000_1234),
        Some(0x1234)
    );
    assert_eq!(Rdram::physical_rdram_offset(0xffff_ffff_a440_0000), None);
    assert_eq!(
        Rdram::physical_rdram_offset(0x0000_0000_8000_1234),
        Some(0x1234)
    );
    assert_eq!(
        Rdram::physical_rdram_offset(0x0000_0000_a000_1234),
        Some(0x1234)
    );
    assert_eq!(Rdram::physical_rdram_offset(0x0000_0000_0000_1234), None);
    assert_eq!(Rdram::physical_rdram_offset(0xffff_ffff_c000_1234), None);
    assert_eq!(Rdram::physical_rdram_offset(0x0000_0001_8000_1234), None);
}

#[test]
fn sparse_direct_windows_share_one_classifier_across_canonical_forms() {
    assert_eq!(
        Rdram::direct_storage_offset(0xffff_ffff_a600_0000),
        Some(0x2600_0000)
    );
    assert_eq!(
        Rdram::direct_storage_offset(0x0000_0000_a600_0000),
        Some(0x2600_0000)
    );
    assert_eq!(
        Rdram::direct_storage_offset(0xffff_ffff_8600_0000),
        Some(0x0600_0000)
    );
    assert_eq!(Rdram::direct_storage_offset(0xffff_ffff_a460_0000), None);
    assert_eq!(Rdram::direct_storage_offset(0x0000_0001_a600_0000), None);
    assert_eq!(Rdram::direct_storage_offset(0xffff_ffff_c600_0000), None);

    let mut bytes = vec![0u8; RDRAM_LEN + 4];
    bytes[RDRAM_LEN..RDRAM_LEN + 4].copy_from_slice(&0x1234_5678u32.to_ne_bytes());
    let mem = Rdram::new(&mut bytes);
    assert_eq!(mem.load_w(0xffff_ffff_8080_0000) as u32, 0x1234_5678);
    assert_eq!(mem.load_w(0x0000_0000_8080_0000) as u32, 0x1234_5678);
    assert_eq!(mem.try_load_w(0xffff_ffff_8080_0000), Ok(0x1234_5678));
}

#[test]
fn kseg0_and_kseg1_loads_and_stores_share_visible_bytes() {
    let mut bytes = [0u8; 16];
    let mut mem = Rdram::new(&mut bytes);
    let kseg0 = 0xffff_ffff_8000_0000;
    let kseg1 = 0xffff_ffff_a000_0000;

    mem.store_w(kseg1, 0x1122_3344);
    assert_eq!(mem.load_w(kseg0) as u32, 0x1122_3344);
    mem.store_h(kseg0 + 4, 0x8567);
    assert_eq!(mem.load_hu(kseg1 + 4), 0x8567);
    mem.store_b(kseg1 + 6, 0xa9);
    assert_eq!(mem.load_bu(kseg0 + 6), 0xa9);

    mem.store_w(0x0000_0000_8000_0008, 0xdead_beef);
    assert_eq!(mem.load_w(0x0000_0000_a000_0008) as u32, 0xdead_beef);
}

#[test]
fn mapped_data_translation_selects_page_half_size_asid_and_access_bits() {
    let mut ctx = RecompContext::new();
    ctx.cop0_entry_hi = 0x0000_002a;
    ctx.tlb_entries.write(
        3,
        TlbEntryRaw {
            page_mask: 0x0000_6000, // paired 16 KiB pages
            entry_hi: 0x0040_002a,
            entry_lo0: (0x20 << 6) | 0x6,
            entry_lo1: (0x30 << 6) | 0x2,
        },
    );

    assert_eq!(
        ctx.translate_data_address(0x0040_1234, DataAccessKind::Load),
        Ok(TranslatedDataAddress::Mapped(0x0002_1234))
    );
    assert_eq!(
        ctx.translate_data_address(0x0040_5234, DataAccessKind::Load),
        Ok(TranslatedDataAddress::Mapped(0x0003_1234))
    );
    assert_eq!(
        ctx.translate_data_address(0x0040_5234, DataAccessKind::Store),
        Err(DataAccessError::Tlb(TlbFault {
            vaddr: 0x0040_5234,
            access: DataAccessKind::Store,
            kind: TlbFaultKind::Modified,
            extended: false,
        }))
    );

    ctx.cop0_entry_hi = 0x0000_002b;
    assert_eq!(
        ctx.translate_data_address(0x0040_1234, DataAccessKind::Load),
        Err(DataAccessError::Tlb(TlbFault {
            vaddr: 0x0040_1234,
            access: DataAccessKind::Load,
            kind: TlbFaultKind::Refill,
            extended: false,
        }))
    );
}

#[test]
fn libultra_invalid_tlb_layout_does_not_create_a_zero_address_multi_match() {
    let mut ctx = RecompContext::new();
    ctx.initialize_invalid_tlb_entries();
    assert_eq!(
        ctx.translate_data_address(4, DataAccessKind::Load),
        Err(DataAccessError::Tlb(TlbFault {
            vaddr: 4,
            access: DataAccessKind::Load,
            kind: TlbFaultKind::Refill,
            extended: false,
        }))
    );

    // Probe slot 0's original VPN2 (0x8000_0000) and slot 1's VPN2
    // (0x8000_2000) BEFORE overwriting slot 0: 32-bit MTC0 EntryHi
    // zero-extends K0BASE, so TLBP misses the sign-extended KSEG0-parked slots.
    ctx.cop0_entry_hi = 0x0000_0000_8000_0000;
    ctx.tlbp_probe();
    assert_eq!(ctx.cop0_index, 0x8000_0000);
    ctx.cop0_entry_hi = 0x0000_0000_8000_2000;
    ctx.tlbp_probe();
    assert_eq!(ctx.cop0_index, 0x8000_0000);

    // Mapping a large (>= 16 KiB) KUSEG page at 0x0000_0000 must not collide
    // with the remaining KSEG0-parked invalid entries 1..31.
    ctx.tlb_entries.write(
        0,
        TlbEntryRaw {
            page_mask: 0x0001_e000, // 64 KiB page pair (128 KiB virtual span)
            entry_hi: 0x0000_0000,
            entry_lo0: (0x0010_0000 >> 6) | 0x7, // V=1, D=1, G=1
            entry_lo1: (0x0011_0000 >> 6) | 0x7,
        },
    );
    assert_eq!(
        ctx.translate_data_address(0x0000_4004, DataAccessKind::Load),
        Ok(TranslatedDataAddress::Mapped(0x0010_4004))
    );

    // Probing the installed KUSEG entry finds index 0; remaining parked slot 1
    // still misses a zero-extended 32-bit K0BASE probe.
    ctx.cop0_entry_hi = 0x0000_0000_0000_0000;
    ctx.tlbp_probe();
    assert_eq!(ctx.cop0_index, 0);
    ctx.cop0_entry_hi = 0x0000_0000_8000_2000;
    ctx.tlbp_probe();
    assert_eq!(ctx.cop0_index, 0x8000_0000);
}

#[test]
fn mapped_physical_address_above_direct_window_is_unbacked_not_aliased() {
    let mut ctx = RecompContext::new();
    ctx.cop0_entry_hi = 0x0040_002a;
    ctx.tlb_entries.write(
        0,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: 0x0040_002a,
            // Figure 3-10 PFN bit 17 becomes PA(29), the first physical byte
            // beyond the N64's 29-bit direct window.
            entry_lo0: (0x0002_0000 << 6) | 0x7,
            entry_lo1: 0x7,
        },
    );
    assert_eq!(
        ctx.translate_data_address(0x0040_0000, DataAccessKind::Load),
        Ok(TranslatedDataAddress::Mapped(0x2000_0000))
    );

    let mut bytes = 0x1000_0000u32.to_ne_bytes();
    let mem = Rdram::new(&mut bytes);
    assert_eq!(
        mem.try_load_w_translated(&ctx, 0x0040_0000),
        Err(DataAccessError::Unbacked { vaddr: 0x0040_0000 })
    );
    assert_eq!(bytes, 0x1000_0000u32.to_ne_bytes());
}

#[test]
fn direct_segments_bypass_tlb_while_mapped_invalid_is_typed() {
    let mut ctx = RecompContext::new();
    ctx.tlb_entries.write(
        0,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: 0xc000_00ff_c000_0000,
            entry_lo0: 1,
            entry_lo1: 1,
        },
    );

    assert_eq!(
        ctx.translate_data_address(0xffff_ffff_8000_0040, DataAccessKind::Load),
        Ok(TranslatedDataAddress::Direct(0xffff_ffff_8000_0040))
    );
    assert_eq!(
        ctx.translate_data_address(0xffff_ffff_a000_0040, DataAccessKind::Store),
        Ok(TranslatedDataAddress::Direct(0xffff_ffff_a000_0040))
    );
    assert_eq!(
        ctx.translate_data_address(0xffff_ffff_c000_0040, DataAccessKind::Load),
        Err(DataAccessError::Tlb(TlbFault {
            vaddr: 0xffff_ffff_c000_0040,
            access: DataAccessKind::Load,
            kind: TlbFaultKind::Invalid,
            extended: false,
        }))
    );
}

#[test]
fn extended_segments_enforce_region_privilege_and_xkphys_width() {
    const STATUS_KSU_USER: u32 = 0b10 << 3;
    const STATUS_KSU_SUPERVISOR: u32 = 0b01 << 3;
    const STATUS_UX: u32 = 1 << 5;
    const STATUS_SX: u32 = 1 << 6;
    const STATUS_KX: u32 = 1 << 7;
    const USER_VA: u64 = 0x0000_0012_3456_0040;
    const SUPERVISOR_VA: u64 = 0x4000_0012_3456_0040;

    let mut user = RecompContext::new();
    user.cop0_status = STATUS_KSU_USER | STATUS_UX;
    user.cop0_entry_hi = 0x2a;
    user.tlb_entries.write(
        4,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: (USER_VA & 0xc000_00ff_ffff_e000) | 0x2a,
            entry_lo0: 0x6,
            entry_lo1: 0x46,
        },
    );
    assert_eq!(
        user.translate_data_address(USER_VA, DataAccessKind::Load),
        Ok(TranslatedDataAddress::Mapped(0x40))
    );
    assert_eq!(
        user.translate_data_address(SUPERVISOR_VA, DataAccessKind::Load),
        Err(DataAccessError::AddressError {
            vaddr: SUPERVISOR_VA,
            access: DataAccessKind::Load,
        })
    );
    assert_eq!(
        user.translate_data_address(0x9000_0000_0000_0040, DataAccessKind::Store),
        Err(DataAccessError::AddressError {
            vaddr: 0x9000_0000_0000_0040,
            access: DataAccessKind::Store,
        })
    );

    let mut supervisor = RecompContext::new();
    supervisor.cop0_status = STATUS_KSU_SUPERVISOR | STATUS_SX;
    supervisor.cop0_entry_hi = 0x2a;
    supervisor.tlb_entries.write(
        4,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: (SUPERVISOR_VA & 0xc000_00ff_ffff_e000) | 0x2a,
            entry_lo0: 0x6,
            entry_lo1: 0x46,
        },
    );
    assert_eq!(
        supervisor.translate_data_address(SUPERVISOR_VA, DataAccessKind::Load),
        Ok(TranslatedDataAddress::Mapped(0x40))
    );
    assert!(matches!(
        supervisor.translate_data_address(0xc000_0012_3456_0040, DataAccessKind::Load),
        Err(DataAccessError::AddressError { .. })
    ));

    let mut kernel = RecompContext::new();
    kernel.cop0_status = STATUS_KX;
    assert_eq!(
        kernel.translate_data_address(0x9000_0000_0000_0040, DataAccessKind::Load),
        Ok(TranslatedDataAddress::DirectPhysical(0x40))
    );
    assert_eq!(
        kernel.translate_data_address(0x9000_0001_0000_0040, DataAccessKind::Load),
        Err(DataAccessError::AddressError {
            vaddr: 0x9000_0001_0000_0040,
            access: DataAccessKind::Load,
        })
    );
}

#[test]
fn extended_tlb_faults_retain_full_address_and_refill_class() {
    const STATUS_KSU_USER: u32 = 0b10 << 3;
    const STATUS_UX: u32 = 1 << 5;
    const VA: u64 = 0x0000_0088_7654_2040;

    let mut ctx = RecompContext::new();
    ctx.cop0_status = STATUS_KSU_USER | STATUS_UX;
    ctx.cop0_entry_hi = 0x51;
    assert_eq!(
        ctx.translate_data_address(VA, DataAccessKind::Load),
        Err(DataAccessError::Tlb(TlbFault {
            vaddr: VA,
            access: DataAccessKind::Load,
            kind: TlbFaultKind::Refill,
            extended: true,
        }))
    );

    ctx.tlb_entries.write(
        2,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: (VA & 0xc000_00ff_ffff_e000) | 0x51,
            entry_lo0: 0x6,
            entry_lo1: 0x46,
        },
    );
    assert_eq!(
        ctx.translate_data_address(VA, DataAccessKind::Load),
        Ok(TranslatedDataAddress::Mapped(0x40))
    );

    let mut changed = ctx.tlb_entries[2];
    changed.entry_hi |= 0x4000_0000_0000_0000;
    ctx.tlb_entries.write(2, changed);
    assert!(matches!(
        ctx.translate_data_address(VA, DataAccessKind::Load),
        Err(DataAccessError::Tlb(TlbFault {
            kind: TlbFaultKind::Refill,
            extended: true,
            ..
        }))
    ));
}

#[test]
fn erl_directs_only_the_low_user_segment_in_both_address_widths() {
    const STATUS_ERL: u32 = 1 << 2;
    const STATUS_KX: u32 = 1 << 7;

    for status in [STATUS_ERL, STATUS_ERL | STATUS_KX] {
        let mut ctx = RecompContext::new();
        ctx.cop0_status = status;
        assert_eq!(
            ctx.translate_data_address(0x1234_5040, DataAccessKind::Load),
            Ok(TranslatedDataAddress::DirectPhysical(0x1234_5040))
        );
    }

    let mut extended = RecompContext::new();
    extended.cop0_status = STATUS_ERL | STATUS_KX;
    assert_eq!(
        extended.translate_data_address(0x0000_0000_8000_0040, DataAccessKind::Load),
        Err(DataAccessError::AddressError {
            vaddr: 0x0000_0000_8000_0040,
            access: DataAccessKind::Load,
        })
    );
}

#[test]
fn diagnostic_instruction_translation_sign_extends_a_32_bit_kseg_address() {
    const STATUS_KX: u32 = 1 << 7;
    let mut ctx = RecompContext::new();
    ctx.cop0_status = STATUS_KX;
    for vaddr in [0x8000_0400, 0xa000_0400] {
        assert_eq!(
            ctx.translate_instruction_address_diagnostic_v1(vaddr)
                .map(|translated| translated.get()),
            Ok(0x400),
            "KX=1 {vaddr:#x} is ckseg0/ckseg1, not xkuseg"
        );
    }
}

#[test]
fn doubleword_cop0_moves_keep_entry_hi_and_the_software_half_of_xcontext() {
    let mut ctx = RecompContext::new();
    ctx.write_cop0_64(10, 0xc000_0088_7654_3f51);
    ctx.cop0_xcontext = 0x0abc_def0;
    ctx.write_cop0_64(20, 0x1234_5679_7fff_ffff);
    assert_eq!(ctx.read_cop0_64(10), 0xc000_0088_7654_2051);
    assert_eq!(ctx.read_cop0_64(20), 0x1234_5678_0abc_def0);
    assert_eq!(ctx.read_cop0(10), 0x7654_2051);
    assert_eq!(ctx.read_cop0(20), 0x0abc_def0);
}

#[test]
fn instruction_translation_returns_physical_identity_for_direct_and_mapped_aliases() {
    let mut ctx = RecompContext::new();
    ctx.tlb_entries.write(
        0,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: 0x0040_0000,
            entry_lo0: ((0x0010_0000 >> 6) & 0x03ff_ffc0) | 0b111,
            entry_lo1: ((0x0030_0000 >> 6) & 0x03ff_ffc0) | 0b111,
        },
    );

    assert_eq!(
        ctx.translate_instruction_address(0x8000_0040),
        Ok(TranslatedInstructionAddress::new(0x40))
    );
    assert_eq!(
        ctx.translate_instruction_address(0xa000_0040),
        Ok(TranslatedInstructionAddress::new(0x40))
    );
    assert_eq!(
        ctx.translate_instruction_address(0x0040_0ffc),
        Ok(TranslatedInstructionAddress::new(0x0010_0ffc))
    );
    assert_eq!(
        ctx.translate_instruction_address(0x0040_1000),
        Ok(TranslatedInstructionAddress::new(0x0030_0000))
    );
}

#[test]
fn diagnostic_instruction_translation_types_undefined_tlb_inputs() {
    let mut unsupported = RecompContext::new();
    unsupported.initialize_invalid_tlb_entries();
    let mut changed = unsupported.tlb_entries[4];
    changed.page_mask = 0x0000_2000;
    unsupported.tlb_entries.write(4, changed);
    assert_eq!(
        unsupported.translate_instruction_address_diagnostic_v1(0x0040_0000),
        Err(
            InstructionTranslationDiagnosticErrorV1::InvalidPageMaskEncoding {
                index: 4,
                page_mask_raw: 0x0000_2000,
            }
        )
    );

    let mut competing = RecompContext::new();
    competing.initialize_invalid_tlb_entries();
    let entry = TlbEntryRaw {
        page_mask: 0,
        entry_hi: 0x0040_0000,
        entry_lo0: ((0x0010_0000 >> 6) & 0x03ff_ffc0) | 0b111,
        entry_lo1: ((0x0030_0000 >> 6) & 0x03ff_ffc0) | 0b111,
    };
    competing.tlb_entries.write(1, entry);
    competing.tlb_entries.write(2, entry);
    assert_eq!(
        competing.translate_instruction_address_diagnostic_v1(0x0040_0040),
        Err(
            InstructionTranslationDiagnosticErrorV1::MultipleTlbMatches {
                vaddr: 0x0040_0040,
                first_index: 1,
                second_index: 2,
            }
        )
    );
}

#[test]
fn user_mode_fetches_only_from_its_own_segment() {
    let mut user = RecompContext::new();
    user.cop0_status = 0b10 << 3;
    assert_eq!(
        user.translate_instruction_address(0x0040_0000),
        Err(DataAccessError::Tlb(TlbFault {
            vaddr: 0x0040_0000,
            access: DataAccessKind::Load,
            kind: TlbFaultKind::Refill,
            extended: false,
        }))
    );
    assert_eq!(
        user.translate_instruction_address(0xffff_ffff_8000_0000),
        Err(DataAccessError::AddressError {
            vaddr: 0xffff_ffff_8000_0000,
            access: DataAccessKind::Load,
        })
    );
}

/// Entry 42 of `docs/HARDWARE-AMBIGUITY.md`, and the 64-bit segments.
#[test]
fn a_fetch_from_a_wide_address_uses_all_of_it() {
    const KX: u32 = 1 << 7;
    let mut ctx = RecompContext::new();
    let page = |entry_hi: u64, physical: u32| TlbEntryRaw {
        page_mask: 0,
        entry_hi,
        entry_lo0: (physical >> 6) | 0b111,
        entry_lo1: 1,
    };
    ctx.tlb_entries.write(0, page(0x0040_0000, 0x0010_0000));
    ctx.tlb_entries.write(1, page(0x0000_0001_0040_0000, 0x0020_0000));
    ctx.tlb_entries.write(2, page(0xc000_0001_0040_0000, 0x0030_0000));
    let at = |physical| Ok(TranslatedInstructionAddress::new(physical));
    let refill = |vaddr, extended| {
        Err(DataAccessError::Tlb(TlbFault {
            vaddr,
            access: DataAccessKind::Load,
            kind: TlbFaultKind::Refill,
            extended,
        }))
    };
    let address_error = |vaddr| {
        Err(DataAccessError::AddressError {
            vaddr,
            access: DataAccessKind::Load,
        })
    };
    const ERL: u32 = 1 << 2;
    let [supervisor, user, reserved] = [0b01, 0b10, 0b11].map(|ksu| ksu << 3);
    for (status, vaddr, want) in [
        // 32-bit addresses: the low word picks the segment.
        (0, 0x0000_0001_0040_0040, at(0x0020_0040)),
        (0, 0xc000_0001_0040_0040, at(0x0030_0040)),
        (0, 0x0000_0002_0040_0040, refill(0x0000_0002_0040_0040, false)),
        (0, 0x0000_0001_8000_0040, at(0x40)),
        (0, 0x9800_0000_a000_0040, at(0x40)),
        (supervisor, 0x0000_0001_0040_0040, at(0x0020_0040)),
        (ERL, 0x0000_0001_0040_0040, at(0x0040_0040)),
        // User mode takes the low word alone, as for a load.
        (user, 0x0000_0001_0040_0040, at(0x0010_0040)),
        (reserved, 0x0000_0001_0040_0040, at(0x0010_0040)),
        (
            user,
            0x0000_0001_0050_0040,
            refill(0x0000_0001_0050_0040, false),
        ),
        (
            user,
            0x0000_0001_8000_0040,
            address_error(0x0000_0001_8000_0040),
        ),
        // 64-bit addresses.
        (KX, 0x0000_0001_0040_0040, at(0x0020_0040)),
        (KX, 0xc000_0001_0040_0040, at(0x0030_0040)),
        (KX, 0x0000_0002_0040_0040, refill(0x0000_0002_0040_0040, true)),
        (KX, 0x9800_0000_0123_4560, at(0x0123_4560)),
        (KX, 0x9800_0001_0000_0000, address_error(0x9800_0001_0000_0000)),
        (KX, 0x0000_0100_0000_0000, address_error(0x0000_0100_0000_0000)),
    ] {
        ctx.cop0_status = status;
        let got = ctx.translate_instruction_address(vaddr);
        assert_eq!(got, want, "{vaddr:#018x} with Status {status:#x}");
    }
}

/// What `tests/cop0_registers.rs` cannot reach: an access with ERL set, and the
/// diagnostic view of an address.
#[test]
fn a_32_bit_address_keeps_only_the_upper_bits_that_count() {
    const ERL: u32 = 1 << 2;
    let mut ctx = RecompContext::new();
    ctx.initialize_invalid_tlb_entries();
    for (index, entry_hi) in [0x0040_0000, 0x4000_0001_0040_0000].into_iter().enumerate() {
        ctx.tlb_entries.write(
            index,
            TlbEntryRaw {
                page_mask: 0,
                entry_hi,
                entry_lo0: (0x1000 * (index as u32 + 1)) >> 6 | 0b111,
                entry_lo1: 1,
            },
        );
    }
    let [supervisor, user, reserved] = [0b01, 0b10, 0b11].map(|ksu| ksu << 3);
    for (status, vaddr, physical) in [
        (0, 0x0000_0000_0040_0040, Some(0x1040)),
        (0, 0x4000_0001_0040_0040, Some(0x2040)),
        (0, 0x7fff_ff01_0040_0040, Some(0x2040)),
        (0, 0x0000_0001_0040_0040, None),
        (0, 0x0000_0000_8000_0040, None),
        (supervisor, 0x4000_0001_0040_0040, Some(0x2040)),
        (user, 0x4000_0001_0040_0040, Some(0x1040)),
        (reserved, 0x4000_0001_0040_0040, Some(0x1040)),
        (reserved, 0xffff_ffff_8000_0040, None),
        (ERL, 0x4000_0001_0040_0040, Some(0x0040_0040)),
        (ERL | user, 0x4000_0001_0040_0040, Some(0x0040_0040)),
        (ERL, 0x4000_0001_8000_0040, None),
    ] {
        ctx.cop0_status = status;
        let got = ctx.translate_load_address_diagnostic_v1(vaddr);
        assert_eq!(got, physical, "{vaddr:#018x} with Status {status:#x}");
        let load = ctx.translate_data_address(vaddr, DataAccessKind::Load);
        assert_eq!(
            load.is_ok(),
            physical.is_some(),
            "{vaddr:#018x} {status:#x}"
        );
    }
}

#[test]
fn a_snapshot_keeps_a_wide_pc_and_refuses_one_that_is_not_wide() {
    let mut ctx = RecompContext::new();
    ctx.wide_pc = crate::WidePc::new(0x9800_0000_0000_3000);
    let mut snapshot = ctx.evidence_snapshot_v1();
    let mut restored = RecompContext::new();
    restored.restore_evidence_snapshot_v1(&snapshot);
    assert_eq!(restored.wide_pc, ctx.wide_pc);
    snapshot.wide_pc = Some(0xffff_ffff_8000_3000);
    assert!(!RecompContext::accepts_evidence_snapshot_v1(&snapshot));
}

#[test]
fn mapped_low_physical_addresses_trap_instead_of_aliasing_rdram() {
    let mut bytes = [0u8; 4];
    let mem = Rdram::new(&mut bytes);
    for address in [
        0x0000_0000_0000_0000,
        0xffff_ffff_c000_0000,
        0x0000_0001_8000_0000,
    ] {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = mem.load_w(address);
        }));
        assert!(
            panic.is_err(),
            "mapped address {address:#018x} did not trap"
        );
    }
}

#[test]
fn checked_accessors_return_typed_faults_for_non_rdram_segments() {
    let mut bytes = [0u8; 16];
    let mut mem = Rdram::new(&mut bytes);
    let mmio = 0xffff_ffff_a460_0010;

    assert_eq!(mem.try_load_w(mmio), Err(mmio));
    assert_eq!(mem.try_load_h(mmio), Err(mmio));
    assert_eq!(mem.try_load_hu(mmio), Err(mmio));
    assert_eq!(mem.try_load_b(mmio), Err(mmio));
    assert_eq!(mem.try_load_bu(mmio), Err(mmio));
    assert_eq!(mem.try_load_wl(0, mmio + 1), Err(mmio + 1));
    assert_eq!(mem.try_load_wr(0, mmio + 2), Err(mmio + 2));
    assert_eq!(mem.try_load_d(mmio), Err(mmio));
    assert_eq!(mem.try_load_dl(0, mmio + 1), Err(mmio + 1));
    assert_eq!(mem.try_load_dr(0, mmio + 2), Err(mmio + 2));
    assert_eq!(mem.try_store_w(mmio, 0), Err(mmio));
    assert_eq!(mem.try_store_h(mmio, 0), Err(mmio));
    assert_eq!(mem.try_store_b(mmio, 0), Err(mmio));
    assert_eq!(mem.try_store_wl(mmio + 1, 0), Err(mmio + 1));
    assert_eq!(mem.try_store_wr(mmio + 2, 0), Err(mmio + 2));
    assert_eq!(mem.try_store_d(mmio, 0), Err(mmio));
    assert_eq!(mem.try_store_dl(mmio + 1, 0), Err(mmio + 1));
    assert_eq!(mem.try_store_dr(mmio + 2, 0), Err(mmio + 2));
    assert_eq!(mem.as_mut_slice(), [0; 16]);
}

#[test]
fn checked_word_accessors_route_translated_mmio_before_backing_rejection() {
    const SI_STATUS: u64 = 0xffff_ffff_a480_0018;

    MMIO_CALLS.with(|calls| calls.set(0));
    let previous_mmio = super::set_mmio_hooks(Some(read_mmio), Some(consume_mmio));
    let mut bytes = [0u8; 16];
    let mut mem = Rdram::new(&mut bytes);
    let ctx = RecompContext::new();

    assert_eq!(mem.try_load_w_translated(&ctx, SI_STATUS), Ok(0));
    assert_eq!(mem.try_store_w_translated(&ctx, SI_STATUS, 3), Ok(()));
    assert_eq!(MMIO_CALLS.with(std::cell::Cell::get), 2);
    assert_eq!(mem.as_mut_slice(), [0; 16]);

    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
}

#[test]
fn subword_rcp_and_pif_accesses_use_big_endian_sysad_lanes() {
    MMIO_CALLS.with(|calls| calls.set(0));
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    let previous_mmio = super::set_mmio_hooks(Some(read_pattern_mmio), Some(consume_mmio));
    let mut bytes = [0u8; 4];
    let mut mem = Rdram::new(&mut bytes);
    const RCP: u64 = 0xffff_ffff_a440_0000;
    const PIF: u64 = 0xffff_ffff_bfc0_07c0;

    assert_eq!(mem.load_b(RCP), -127);
    assert_eq!(mem.load_bu(RCP + 1), 0xa2);
    assert_eq!(mem.load_h(RCP), -32350);
    assert_eq!(mem.load_hu(RCP + 2), 0xc3e4);
    assert_eq!(mem.try_load_bu(PIF + 3), Ok(0xe4));
    assert_eq!(mem.try_load_hu(PIF + 2), Ok(0xc3e4));

    // n64-systemtest `spmem: SB`, `spmem: SH` and `pifram: SB`.
    mem.store_b(RCP, 0x1234_5678);
    mem.store_b(RCP + 3, 0x1234_5678);
    mem.store_h(RCP, 0x1234_5678);
    assert_eq!(mem.try_store_h(RCP + 2, 0x1234_5678), Ok(()));
    assert_eq!(mem.try_store_b(PIF + 1, 0x1234_5678), Ok(()));
    assert_eq!(
        MMIO_WRITES.with(|writes| writes.borrow().clone()),
        vec![
            (RCP, 0x7800_0000),
            (RCP, 0x1234_5678),
            (RCP, 0x5678_0000),
            (RCP, 0x1234_5678),
            (PIF, 0x5678_0000),
        ]
    );
    assert_eq!(mem.as_mut_slice(), [0; 4]);
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
}

/// The PI bus takes a subword access at its own halfword, the PIF and the RCP
/// registers at the aligned word (n64brew "Memory map").
#[test]
fn subword_accesses_reach_the_pi_bus_at_their_own_halfword() {
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    MMIO_READ_ADDRESSES.with(|reads| reads.borrow_mut().clear());
    let previous_mmio = super::set_mmio_hooks(Some(read_recorded_pattern_mmio), Some(consume_mmio));
    let mut bytes = [0u8; 4];
    let mut mem = Rdram::new(&mut bytes);
    let halfword = |base: u64| (base, base + 2);
    let word = |base: u64| (base, base);
    for (low, high) in [
        word(0xffff_ffff_a480_0000),
        halfword(0xffff_ffff_a500_0000),
        halfword(0xffff_ffff_a800_0000),
        halfword(0xffff_ffff_b000_0000),
        halfword(0x0000_0000_9000_0000),
        halfword(0xffff_ffff_bfbf_fffc),
        word(0xffff_ffff_bfc0_07c0),
        halfword(0xffff_ffff_bfd0_0000),
        halfword(0x9000_0000_2000_0000),
    ] {
        assert_eq!(mem.load_hu(low), 0x81a2);
        assert_eq!(mem.load_hu(low + 2), 0xc3e4);
        assert_eq!(mem.load_bu(low + 1), 0xa2);
        assert_eq!(mem.load_bu(low + 3), 0xe4);
        assert_eq!(
            MMIO_READ_ADDRESSES.with(|reads| reads.take()),
            [low, high, low, high],
            "{low:#x}"
        );
        mem.store_h(low + 2, 0x5678);
        mem.store_b(low + 1, 0x12);
        assert_eq!(
            MMIO_WRITES.with(|writes| writes.take()),
            [(high, 0x5678), (low, 0x0012_0000)],
            "{low:#x}"
        );
    }
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
}

/// A cached (KSEG0) SP DMEM/IMEM access reaches the device through its KSEG1
/// alias; subword stores merge into the current word instead of zeroing the
/// other lanes, and cached RCP registers are passed through un-aliased.
#[test]
fn cached_sp_memory_aliases_reach_the_device_and_merge_subword_stores() {
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    MMIO_READ_ADDRESSES.with(|reads| reads.borrow_mut().clear());
    let previous_mmio =
        super::set_mmio_hooks(Some(read_recorded_pattern_mmio), Some(consume_mmio));
    let mut bytes = [0u8; 4];
    let mut mem = Rdram::new(&mut bytes);
    const DMEM_CACHED: u64 = 0xffff_ffff_8400_0000;
    const DMEM_UNCACHED: u64 = 0xffff_ffff_a400_0000;
    const IMEM_LAST_CACHED: u64 = 0xffff_ffff_8400_1ffc;
    const SP_STATUS_CACHED: u64 = 0xffff_ffff_8404_0010;

    assert_eq!(mem.try_store_w(DMEM_CACHED, 0x1122_3344), Ok(()));
    assert_eq!(mem.try_load_w(IMEM_LAST_CACHED), Ok(0x81a2_c3e4_u32 as i32));
    assert_eq!(mem.try_load_bu(DMEM_CACHED + 1), Ok(0xa2));
    assert_eq!(mem.try_store_b(DMEM_CACHED + 1, 0xabcd_ef12), Ok(()));
    assert_eq!(mem.try_store_h(DMEM_CACHED + 2, 0xabcd_5678), Ok(()));
    mem.store_w(0x0000_0000_8400_0004, 7);

    assert_eq!(
        MMIO_WRITES.with(|writes| writes.borrow().clone()),
        vec![
            (DMEM_UNCACHED, 0x1122_3344),
            (DMEM_UNCACHED, 0x8112_c3e4),
            (DMEM_UNCACHED, 0x81a2_5678),
            (0x0000_0000_a400_0004, 7),
        ]
    );
    assert_eq!(
        MMIO_READ_ADDRESSES.with(|reads| reads.borrow().clone()),
        vec![
            0xffff_ffff_a400_1ffc,
            DMEM_UNCACHED,
            DMEM_UNCACHED,
            DMEM_UNCACHED,
        ]
    );

    // A cached RCP register reaches the hook un-aliased; the installed
    // device hook (fn64-abi `live_device_mmio_addr`) accepts only KSEG1
    // register addresses, so it stays an unbacked fault there.
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    assert_eq!(mem.try_store_w(SP_STATUS_CACHED, 1), Ok(()));
    assert_eq!(
        MMIO_WRITES.with(|writes| writes.borrow().clone()),
        vec![(SP_STATUS_CACHED, 1)]
    );
    assert_eq!(mem.as_mut_slice(), [0; 4]);
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
}

/// SP DMEM/IMEM repeat every 8 KiB through physical `0x0404_0000` (ares
/// `RSP::readWord`/`writeWord`); a memset that runs past `SP_IMEM_END`
/// lands on the mirror. Uncached mirror stores put the shifted
/// register on the bus.
#[test]
fn sp_memory_mirrors_reach_the_canonical_device_word_in_both_segments() {
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    MMIO_READ_ADDRESSES.with(|reads| reads.borrow_mut().clear());
    let previous_mmio =
        super::set_mmio_hooks(Some(read_recorded_pattern_mmio), Some(consume_mmio));
    let mut bytes = [0u8; 4];
    let mut mem = Rdram::new(&mut bytes);

    assert_eq!(mem.try_store_w(0xffff_ffff_8400_2000, 0x0102_0304), Ok(()));
    assert_eq!(mem.try_store_w(0xffff_ffff_a403_fffc, 0x0506_0708), Ok(()));
    assert_eq!(mem.try_store_b(0xffff_ffff_a400_3001, 0x99), Ok(()));
    assert_eq!(mem.try_load_w(0xffff_ffff_8402_1004), Ok(0x81a2_c3e4_u32 as i32));
    // Cached subword stores at every remaining lane merge into the word the
    // recording hook reads back (0x81a2_c3e4).
    assert_eq!(mem.try_store_b(0xffff_ffff_8400_0010, 0x11), Ok(()));
    assert_eq!(mem.try_store_b(0xffff_ffff_8400_0012, 0x22), Ok(()));
    assert_eq!(mem.try_store_b(0xffff_ffff_8400_0013, 0x33), Ok(()));
    assert_eq!(mem.try_store_h(0xffff_ffff_8400_0010, 0xabcd_4455), Ok(()));

    assert_eq!(
        MMIO_WRITES.with(|writes| writes.borrow().clone()),
        vec![
            (0xffff_ffff_a400_0000, 0x0102_0304),
            (0xffff_ffff_a400_1ffc, 0x0506_0708),
            (0xffff_ffff_a400_1000, 0x0099_0000),
            (0xffff_ffff_a400_0010, 0x11a2_c3e4),
            (0xffff_ffff_a400_0010, 0x81a2_22e4),
            (0xffff_ffff_a400_0010, 0x81a2_c333),
            (0xffff_ffff_a400_0010, 0x4455_c3e4),
        ]
    );
    assert_eq!(
        MMIO_READ_ADDRESSES.with(|reads| reads.borrow().clone()),
        vec![
            0xffff_ffff_a400_1004,
            0xffff_ffff_a400_0010,
            0xffff_ffff_a400_0010,
            0xffff_ffff_a400_0010,
            0xffff_ffff_a400_0010,
        ]
    );

    // SP_MEM_ADDR at physical 0x0404_0000 is the first register past the
    // mirror window and must reach the hook un-aliased in both segments.
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    assert_eq!(mem.try_store_w(0xffff_ffff_a404_0000, 0x10), Ok(()));
    assert_eq!(mem.try_store_w(0xffff_ffff_8404_0000, 0x20), Ok(()));
    assert_eq!(
        MMIO_WRITES.with(|writes| writes.borrow().clone()),
        vec![(0xffff_ffff_a404_0000, 0x10), (0xffff_ffff_8404_0000, 0x20)]
    );
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
}

#[test]
fn unsupported_wide_and_partial_word_mmio_accesses_trap_before_any_side_effect() {
    OBSERVED_WRITES.with(|writes| writes.borrow_mut().clear());
    MMIO_CALLS.with(|calls| calls.set(0));
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    let previous_observer = super::set_write_observer(Some(observe_write));
    let previous_mmio = super::set_mmio_hooks(Some(read_mmio), Some(consume_mmio));
    let mut bytes = [0u8; 4];
    let mut mem = Rdram::new(&mut bytes);

    let operations: [RdramOperation; 4] = [
        |mem| {
            let _ = mem.load_d(0xffff_ffff_a400_0000);
        },
        |mem| mem.store_d(0xffff_ffff_8400_0000, 1),
        |mem| mem.store_wl(0xffff_ffff_a440_0001, 1),
        |mem| mem.store_wr(0xffff_ffff_a440_0002, 1),
    ];
    for operation in operations {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            operation(&mut mem);
        }));
        assert!(panic.is_err(), "non-word MMIO access did not trap");
    }

    assert_eq!(MMIO_CALLS.with(std::cell::Cell::get), 0);
    assert!(MMIO_WRITES.with(|writes| writes.borrow().is_empty()));
    assert!(OBSERVED_WRITES.with(|writes| writes.borrow().is_empty()));
    assert_eq!(mem.as_mut_slice(), [0; 4]);

    mem.store_wl(0xffff_ffff_a440_0000, 0x1122_3344);
    mem.store_wr(0xffff_ffff_a440_0003, 0x5566_7788);
    assert_eq!(
        MMIO_CALLS.with(std::cell::Cell::get),
        2,
        "full-selector SWL/SWR must issue one write each with no MMIO pre-read"
    );
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    mem.store_d(0xffff_ffff_bfc0_07c0, 0x1122_3344_5566_7788);
    mem.store_d(0xffff_ffff_a3f0_0008, 0x1122_3344_5566_7788);
    assert_eq!(
        MMIO_WRITES.with(|writes| writes.borrow().clone()),
        vec![
            (0xffff_ffff_bfc0_07c0, 0x1122_3344),
            (0xffff_ffff_a3f0_0008, 0x1122_3344),
            (0xffff_ffff_a3f0_000c, 0x5566_7788),
        ]
    );
    assert!(OBSERVED_WRITES.with(|writes| writes.borrow().is_empty()));
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
    super::set_write_observer(previous_observer);
}

#[test]
fn misaligned_aligned_accessors_trap_before_bytes_or_events_change() {
    OBSERVED_WRITES.with(|writes| writes.borrow_mut().clear());
    let previous_observer = super::set_write_observer(Some(observe_write));
    let mut bytes = [0x5au8; 16];
    let before = bytes;
    let mut mem = Rdram::new(&mut bytes);
    let operations: [RdramOperation; 6] = [
        |mem| {
            let _ = mem.load_h(0xffff_ffff_8000_0001);
        },
        |mem| mem.store_h(0xffff_ffff_a000_0001, 1),
        |mem| {
            let _ = mem.load_w(0xffff_ffff_8000_0002);
        },
        |mem| mem.store_w(0xffff_ffff_a000_0002, 1),
        |mem| {
            let _ = mem.load_d(0xffff_ffff_8000_0004);
        },
        |mem| mem.store_d(0xffff_ffff_a000_0004, 1),
    ];
    for operation in operations {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            operation(&mut mem);
        }));
        assert!(panic.is_err(), "misaligned access did not trap");
    }
    assert_eq!(bytes, before);
    assert!(OBSERVED_WRITES.with(|writes| writes.borrow().is_empty()));
    super::set_write_observer(previous_observer);
}

#[test]
fn consumed_mmio_store_does_not_report_an_rdram_write() {
    OBSERVED_WRITES.with(|writes| writes.borrow_mut().clear());
    let previous_observer = super::set_write_observer(Some(observe_write));
    let previous_mmio = super::set_mmio_hooks(None, Some(consume_mmio));
    let mut bytes = [0u8; 4];
    let mut mem = Rdram::new(&mut bytes);

    mem.store_w(0xFFFF_FFFF_A460_0000, 0x1234_5678);

    assert!(OBSERVED_WRITES.with(|writes| writes.borrow().is_empty()));
    assert_eq!(bytes, [0; 4]);
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
    super::set_write_observer(previous_observer);
}

#[test]
fn rdram_stores_skip_mmio_hook_while_kseg0_and_kseg1_pif_still_route_to_mmio() {
    MMIO_CALLS.with(|calls| calls.set(0));
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    OBSERVED_WRITES.with(|writes| writes.borrow_mut().clear());
    let previous_observer = super::set_write_observer(Some(observe_write));
    let previous_mmio = super::set_mmio_hooks(None, Some(consume_mmio));
    let mut bytes = [0u8; 16];
    let mut mem = Rdram::new(&mut bytes);

    mem.store_w(0xFFFF_FFFF_8000_0000, 0x1122_3344);
    mem.store_w(0xFFFF_FFFF_A000_0004, 0x5566_7788);
    assert_eq!(
        MMIO_CALLS.with(std::cell::Cell::get),
        0,
        "canonical RDRAM stores must bypass the MMIO write hook"
    );
    assert_eq!(mem.load_w(0xFFFF_FFFF_8000_0000) as u32, 0x1122_3344);
    assert_eq!(mem.load_w(0xFFFF_FFFF_A000_0004) as u32, 0x5566_7788);

    const KSEG0_PIF: u64 = 0xFFFF_FFFF_9FC0_07C0;
    const KSEG1_PIF: u64 = 0xFFFF_FFFF_BFC0_07C0;
    const RCP_VI: u64 = 0xFFFF_FFFF_A440_0000;
    mem.store_w(KSEG0_PIF, 0x0000_0008);
    mem.store_w(KSEG1_PIF, 0x0000_0009);
    mem.store_w(RCP_VI, 0x0000_000a);
    assert_eq!(
        MMIO_WRITES.with(|writes| writes.borrow().clone()),
        vec![
            (KSEG0_PIF, 0x0000_0008),
            (KSEG1_PIF, 0x0000_0009),
            (RCP_VI, 0x0000_000a),
        ]
    );
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
    super::set_write_observer(previous_observer);
}

#[test]
fn guest_write_tokens_change_only_for_intersecting_pages_and_new_sessions() {
    let previous = super::set_guest_write_boundary_observer(None);
    let first = super::guest_write_token(0x2000, 0x1000);
    super::notify_host_abi_write(0x5000, 4);
    assert_eq!(super::guest_write_token(0x2000, 0x1000), first);
    super::notify_host_abi_write(0x2fff, 2);
    let written = super::guest_write_token(0x2000, 0x1000);
    assert_ne!(written, first);

    super::set_guest_write_boundary_observer(None);
    assert_ne!(super::guest_write_token(0x2000, 0x1000), written);
    super::set_guest_write_boundary_observer(previous);
}

#[test]
fn guest_write_epoch_keeps_advancing_past_u32_max() {
    let previous = super::set_guest_write_boundary_observer(None);
    super::host::seed_guest_write_epoch(u64::from(u32::MAX) - 1);
    let mut memory = vec![0u8; super::RDRAM_LEN];
    let mut mem = super::Rdram::new(&mut memory);
    let untouched = super::guest_write_token(0x9000, 4);
    let mut last_epoch = super::guest_write_epoch();
    let mut last_token = super::guest_write_token(0x5000, 4);
    for step in 0..4 {
        if step % 2 == 0 {
            mem.store_w(0xffff_ffff_8000_5000, step);
        } else {
            super::notify_sp_dma_write(0x4ffc, 8);
        }
        let (epoch, token) = (
            super::guest_write_epoch(),
            super::guest_write_token(0x5000, 4),
        );
        assert_eq!(epoch, last_epoch + 1, "write {step}");
        assert_eq!(token, epoch, "write {step}");
        assert_ne!(token, last_token, "write {step}");
        (last_epoch, last_token) = (epoch, token);
    }
    assert!(last_epoch > u64::from(u32::MAX));
    assert_eq!(super::guest_write_token(0x9000, 4), untouched);

    super::set_guest_write_boundary_observer(previous);
    assert_ne!(super::guest_write_token(0x9000, 4), untouched);
    assert!(super::guest_write_epoch() > last_epoch);
}

#[test]
fn rn_finite_fast_selection_matches_complete_instruction_state() {
    #[derive(Clone, Copy)]
    enum Op {
        Add,
        Sub,
        Mul,
    }

    fn run(context: &mut RecompContext, op: Op, fast: bool, fd: u8, fs: u8, ft: u8) -> bool {
        match op {
            Op::Add => context.fpu_add_s_selected(fd, fs, ft, fast),
            Op::Sub => context.fpu_sub_s_selected(fd, fs, ft, fast),
            Op::Mul => context.fpu_mul_s_selected(fd, fs, ft, fast),
        }
    }

    fn check(op: Op, a: u32, b: u32, fcsr: u32, fd: u8, fs: u8, ft: u8) {
        let mut control = RecompContext::default();
        control.fcsr = fcsr;
        control.set_f_bits(fd, 0xdead_beef);
        control.set_f_bits(fs, a);
        control.set_f_bits(ft, b);
        let mut candidate = control.clone();
        let control_trap = run(&mut control, op, false, fd, fs, ft);
        let candidate_trap = run(&mut candidate, op, true, fd, fs, ft);
        assert_eq!(candidate_trap, control_trap);
        assert_eq!(
            candidate.evidence_snapshot_v1(),
            control.evidence_snapshot_v1()
        );
    }

    let mut cached = RecompContext::default();
    cached.rn_finite_fast_selected = true;
    cached.rn_finite_fast_active = true;
    cached.write_fcr(31, 1);
    assert!(!cached.rn_finite_fast_active);
    cached.write_fcr(31, 0);
    assert!(cached.rn_finite_fast_active);

    for fs_bit in [0, 1 << 24] {
        check(
            Op::Add,
            1.0f32.to_bits(),
            2.0f32.to_bits(),
            fs_bit | (0x3f << 12),
            6,
            2,
            4,
        );
        check(
            Op::Add,
            1.0f32.to_bits(),
            (2.0f32).powi(-30).to_bits(),
            fs_bit,
            6,
            2,
            4,
        );
        check(
            Op::Add,
            1.0f32.to_bits(),
            (2.0f32).powi(-30).to_bits(),
            fs_bit | (1 << 7) | (1 << 3),
            6,
            2,
            4,
        );
        check(
            Op::Mul,
            1.5f32.to_bits(),
            3.25f32.to_bits(),
            fs_bit,
            2,
            2,
            4,
        );
        check(
            Op::Sub,
            1.0f32.to_bits(),
            (2.0f32).powi(-25).to_bits(),
            fs_bit | 1,
            6,
            2,
            4,
        );

        for (op, a, b) in [
            (Op::Add, 0x7fc0_0000, 1.0f32.to_bits()),
            (Op::Sub, f32::INFINITY.to_bits(), f32::INFINITY.to_bits()),
            (Op::Mul, f32::MAX.to_bits(), 2.0f32.to_bits()),
            (Op::Mul, f32::MIN_POSITIVE.to_bits(), 0.5f32.to_bits()),
            (Op::Add, 1, 1.0f32.to_bits()),
        ] {
            check(op, a, b, fs_bit, 6, 2, 4);
        }
    }
}

#[test]
fn rn_finite_fast_double_selection_matches_complete_instruction_state() {
    #[derive(Clone, Copy)]
    enum Op {
        Add,
        Sub,
        Mul,
    }

    fn run(context: &mut RecompContext, op: Op, fast: bool, fd: u8, fs: u8, ft: u8) -> bool {
        match op {
            Op::Add => context.fpu_add_d_selected(fd, fs, ft, fast),
            Op::Sub => context.fpu_sub_d_selected(fd, fs, ft, fast),
            Op::Mul => context.fpu_mul_d_selected(fd, fs, ft, fast),
        }
    }

    fn check(op: Op, a: u64, b: u64, fcsr: u32, cop0_status: u32, fd: u8, fs: u8, ft: u8) {
        let mut control = RecompContext::default();
        control.fcsr = fcsr;
        control.cop0_status = cop0_status;
        control.set_d_bits(fd, 0xdead_beef_cafe_babe);
        control.set_d_bits(fs, a);
        control.set_d_bits(ft, b);
        let mut candidate = control.clone();
        let control_trap = run(&mut control, op, false, fd, fs, ft);
        let candidate_trap = run(&mut candidate, op, true, fd, fs, ft);
        assert_eq!(candidate_trap, control_trap);
        assert_eq!(
            candidate.evidence_snapshot_v1(),
            control.evidence_snapshot_v1()
        );
    }

    for cop0_status in [0u32, super::COP0_STATUS_FR] {
        for fs_bit in [0u32, 1 << 24] {
            check(
                Op::Add,
                1.0f64.to_bits(),
                2.0f64.to_bits(),
                fs_bit | (0x3f << 12),
                cop0_status,
                6,
                2,
                4,
            );
            check(
                Op::Add,
                1.0f64.to_bits(),
                (2.0f64).powi(-60).to_bits(),
                fs_bit,
                cop0_status,
                6,
                2,
                4,
            );
            check(
                Op::Add,
                1.0f64.to_bits(),
                (2.0f64).powi(-60).to_bits(),
                fs_bit | (1 << 7) | (1 << 3),
                cop0_status,
                6,
                2,
                4,
            );
            check(
                Op::Mul,
                1.5f64.to_bits(),
                3.25f64.to_bits(),
                fs_bit,
                cop0_status,
                2,
                2,
                4,
            );
            check(
                Op::Mul,
                (1.0f64 + (2.0f64).powi(-52)).to_bits(),
                (1.0f64 + (2.0f64).powi(-52)).to_bits(),
                fs_bit | (1 << 7),
                cop0_status,
                6,
                2,
                4,
            );
            check(
                Op::Sub,
                1.0f64.to_bits(),
                (2.0f64).powi(-54).to_bits(),
                fs_bit | 1,
                cop0_status,
                6,
                2,
                4,
            );

            for (op, a, b) in [
                (Op::Add, 0x7ff8_0000_0000_0000, 1.0f64.to_bits()),
                (Op::Sub, f64::INFINITY.to_bits(), f64::INFINITY.to_bits()),
                (Op::Mul, f64::MAX.to_bits(), 2.0f64.to_bits()),
                (Op::Mul, f64::MIN_POSITIVE.to_bits(), 0.5f64.to_bits()),
                (Op::Add, 1, 1.0f64.to_bits()),
                (Op::Sub, 0.0f64.to_bits(), 0.0f64.to_bits()),
                (Op::Sub, (-0.0f64).to_bits(), 0.0f64.to_bits()),
            ] {
                check(op, a, b, fs_bit, cop0_status, 6, 2, 4);
            }
        }
    }
}

#[test]
fn kseg0_fast_path_rdram_accessors_match_independent_big_endian_oracle() {
    const TEST_LEN: usize = super::RDRAM_LEN + 16;
    let mut rdram_backing = vec![0u8; TEST_LEN];
    // Independent architectural big-endian memory oracle (no ^2/^3 word swizzle).
    let mut oracle_be = vec![0u8; TEST_LEN];

    let mut expected_events: Vec<GuestWriteEvent> = Vec::new();
    OBSERVED_WRITES.with(|writes| writes.borrow_mut().clear());
    let previous_observer = super::set_write_observer(Some(observe_write));
    let previous_boundary = super::set_guest_write_boundary_observer(None);

    let mut mem = Rdram::new(&mut rdram_backing);

    let aliases = |phys: u32| -> [u64; 4] {
        let p = u64::from(phys);
        [
            0xFFFF_FFFF_8000_0000u64 + p, // sign-extended KSEG0 (fast path when < RDRAM_LEN)
            0x0000_0000_8000_0000u64 + p, // zero-extended KSEG0 (slow path)
            0xFFFF_FFFF_A000_0000u64 + p, // sign-extended KSEG1 (slow path)
            0x0000_0000_A000_0000u64 + p, // zero-extended KSEG1 (slow path)
        ]
    };

    let sample_offsets: &[u32] = &[
        0x0000_0000,
        0x0000_0008,
        0x0000_0FF8,
        0x0000_1000,
        0x0000_2340,
        (super::RDRAM_LEN - 16) as u32,
        (super::RDRAM_LEN - 8) as u32,
    ];

    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next_u64 = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    for &base in sample_offsets {
        let untouched_page = if base < 0x10_0000 { 0x40_0000 } else { 0x10_0000 };
        let untouched_token = super::guest_write_token(untouched_page, 0x1000);
        let touched_token_before = super::guest_write_token(base, 8);

        for sub in 0u32..8 {
            let off = base + sub;
            let val = next_u64() as u8;
            let addr = aliases(off)[(sub as usize) % 4];
            mem.store_b(addr, 0xabcd_ef00 | u32::from(val));
            oracle_be[off as usize] = val;
            expected_events.push(GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: off,
                len: 1,
            });
        }
        assert_ne!(super::guest_write_token(base, 8), touched_token_before);
        assert_eq!(super::guest_write_token(untouched_page, 0x1000), untouched_token);

        for half in (0u32..8).step_by(2) {
            let off = base + half;
            let val = next_u64() as u16;
            let addr = aliases(off)[((half / 2) as usize) % 4];
            mem.store_h(addr, 0xabcd_0000 | u32::from(val));
            oracle_be[off as usize..off as usize + 2].copy_from_slice(&val.to_be_bytes());
            expected_events.push(GuestWriteEvent::NonRdpWrite16 {
                channel: WriterChannel::CpuInstructionStore,
                logical_offset: off,
                value: val,
            });
        }

        for word in (0u32..8).step_by(4) {
            let off = base + word;
            let val = next_u64() as u32;
            let addr = aliases(off)[((word / 4) as usize) % 4];
            mem.store_w(addr, val);
            oracle_be[off as usize..off as usize + 4].copy_from_slice(&val.to_be_bytes());
            expected_events.push(GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: off,
                len: 4,
            });
        }

        let dword_val = next_u64();
        mem.store_d(aliases(base)[0], dword_val);
        oracle_be[base as usize..base as usize + 8].copy_from_slice(&dword_val.to_be_bytes());
        expected_events.push(GuestWriteEvent::Range {
            channel: WriterChannel::CpuInstructionStore,
            physical_offset: base,
            len: 8,
        });

        // Cross-verify every width through all four aliases against the big-endian oracle.
        for addr_idx in 0..4 {
            for sub in 0u32..8 {
                let off = base + sub;
                let addr = aliases(off)[addr_idx];
                let expected = oracle_be[off as usize];
                assert_eq!(mem.load_bu(addr), expected);
                assert_eq!(mem.load_b(addr), expected as i8);
            }
            for half in (0u32..8).step_by(2) {
                let off = base + half;
                let addr = aliases(off)[addr_idx];
                let expected = u16::from_be_bytes([oracle_be[off as usize], oracle_be[off as usize + 1]]);
                assert_eq!(mem.load_hu(addr), expected);
                assert_eq!(mem.load_h(addr), expected as i16);
            }
            for word in (0u32..8).step_by(4) {
                let off = base + word;
                let addr = aliases(off)[addr_idx];
                let expected = u32::from_be_bytes([
                    oracle_be[off as usize],
                    oracle_be[off as usize + 1],
                    oracle_be[off as usize + 2],
                    oracle_be[off as usize + 3],
                ]);
                assert_eq!(mem.load_w(addr), expected as i32);
            }
            let expected_d = u64::from_be_bytes(oracle_be[base as usize..base as usize + 8].try_into().unwrap());
            assert_eq!(mem.load_d(aliases(base)[addr_idx]), expected_d);
        }
    }

    // Just past RDRAM_LEN on an oversized sparse backing: readable/writable via
    // slow path, but must not emit physical RDRAM write events.
    let sparse_vaddr = 0xFFFF_FFFF_8000_0000u64 + super::RDRAM_LEN as u64;
    mem.store_w(sparse_vaddr, 0xCAFE_BABE);
    assert_eq!(mem.load_w(sparse_vaddr) as u32, 0xCAFE_BABE);
    mem.store_h(sparse_vaddr + 4, 0xBEEF);
    assert_eq!(mem.load_hu(sparse_vaddr + 4), 0xBEEF);
    mem.store_b(sparse_vaddr + 6, 0x5A);
    assert_eq!(mem.load_bu(sparse_vaddr + 6), 0x5A);
    mem.store_d(sparse_vaddr + 8, 0x0123_4567_89AB_CDEF);
    assert_eq!(mem.load_d(sparse_vaddr + 8), 0x0123_4567_89AB_CDEF);

    assert_eq!(
        OBSERVED_WRITES.with(|writes| writes.borrow().clone()),
        expected_events
    );

    // Short backing (< RDRAM_LEN): fast-path range check succeeds on RDRAM_LEN
    // but falls through to slow path and traps when past self.mem.len().
    let mut short_backing = [0x33u8; 16];
    let mut short_mem = Rdram::new(&mut short_backing);
    const OOB: u64 = 0xFFFF_FFFF_8000_0010;
    let oob_ops: [RdramOperation; 9] = [
        |m| {
            let _ = m.load_bu(OOB);
        },
        |m| {
            let _ = m.load_b(OOB);
        },
        |m| {
            let _ = m.load_h(OOB);
        },
        |m| {
            let _ = m.load_w(OOB);
        },
        |m| {
            let _ = m.load_d(OOB);
        },
        |m| m.store_b(OOB, 1),
        |m| m.store_h(OOB, 1),
        |m| m.store_w(OOB, 1),
        |m| m.store_d(OOB, 1),
    ];
    for op in oob_ops {
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&mut short_mem))).is_err(),
            "short backing out-of-bounds KSEG0 access must trap"
        );
    }

    super::set_guest_write_boundary_observer(previous_boundary);
    super::set_write_observer(previous_observer);
}

thread_local! {
    static IP2_LEVEL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn ip2_level() -> bool {
    IP2_LEVEL.with(std::cell::Cell::get)
}

/// An MI_MASK write that exposes an already-pending source raises IP2.
fn unmask_raises_ip2(_vaddr: u64, _value: u32) -> bool {
    IP2_LEVEL.with(|level| level.set(true));
    true
}

const STATUS_IE: u32 = 1;
const STATUS_EXL: u32 = 1 << 1;
const STATUS_IM2: u32 = 1 << 10;
const STATUS_IM7: u32 = 1 << 15;

/// ERET from an exception frame into `status` with nothing latched in Cause,
/// so only the live RCP line can open the window.
fn eret_into_live_line(status: u32, line: bool) -> bool {
    IP2_LEVEL.with(|level| level.set(line));
    let previous = super::set_rcp_interrupt_line(Some(ip2_level));
    let mut ctx = RecompContext::new();
    ctx.cop0_status = status | STATUS_EXL;
    ctx.cop0_epc = 0xffff_ffff_8000_0300;
    assert_eq!(ctx.exception_return_pc(), 0x8000_0300);
    let requested = super::take_interrupt_window_boundary();
    super::set_rcp_interrupt_line(previous);
    requested
}

#[test]
fn eret_into_an_enabled_context_with_the_live_rcp_line_high_opens_the_window() {
    assert!(eret_into_live_line(STATUS_IE | STATUS_IM2, true));
}

#[test]
fn the_live_rcp_line_opens_no_window_unless_status_admits_it() {
    assert!(!eret_into_live_line(STATUS_IE | STATUS_IM2, false), "line low");
    assert!(!eret_into_live_line(STATUS_IM2, true), "Status.IE clear");
    assert!(!eret_into_live_line(STATUS_IE | STATUS_IM7, true), "IP2 masked by Status.IM");
}

#[test]
fn mtc0_status_opens_the_window_on_the_live_rcp_line() {
    IP2_LEVEL.with(|level| level.set(true));
    let previous = super::set_rcp_interrupt_line(Some(ip2_level));
    let mut ctx = RecompContext::new();
    ctx.write_cop0(12, STATUS_IM2);
    assert!(!super::take_interrupt_window_boundary(), "IE still clear");
    ctx.write_cop0(12, STATUS_IM2 | STATUS_IE);
    assert!(super::take_interrupt_window_boundary(), "MTC0 Status opened IP2");
    super::set_rcp_interrupt_line(previous);
}

#[test]
fn an_mmio_write_that_raises_the_rcp_line_opens_the_window() {
    const MI_MASK: u64 = 0xffff_ffff_a430_000c;
    IP2_LEVEL.with(|level| level.set(false));
    let previous_line = super::set_rcp_interrupt_line(Some(ip2_level));
    let previous_mmio = super::set_mmio_hooks(Some(read_mmio), Some(unmask_raises_ip2));
    let mut bytes = [0u8; 16];
    let mut mem = Rdram::new(&mut bytes);
    let ctx = RecompContext::new();

    assert_eq!(mem.try_store_w_translated(&ctx, MI_MASK, 0x10), Ok(()));
    assert!(super::take_interrupt_window_boundary(), "IP2 rose across the write");
    assert_eq!(mem.try_store_w_translated(&ctx, MI_MASK, 0x10), Ok(()));
    assert!(
        !super::take_interrupt_window_boundary(),
        "a write that leaves IP2 high is not a new edge"
    );

    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
    super::set_rcp_interrupt_line(previous_line);
}

thread_local! {
    static SWITCH_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn switch_held() -> bool {
    SWITCH_HELD.with(std::cell::Cell::get)
}

/// MTC0 Status from `from` to `to` with nothing latched and the RCP line low,
/// so only the held-switch probe can open the window.
fn status_write_with_switch_held(from: u32, to: u32, held: bool) -> bool {
    SWITCH_HELD.with(|cell| cell.set(held));
    let previous = super::set_held_thread_switch(Some(switch_held));
    let mut ctx = RecompContext::new();
    ctx.write_cop0(12, from);
    super::take_interrupt_window_boundary();
    ctx.write_cop0(12, to);
    let requested = super::take_interrupt_window_boundary();
    super::set_held_thread_switch(previous);
    requested
}

#[test]
fn reopening_ie_with_a_thread_switch_held_opens_the_window() {
    assert!(status_write_with_switch_held(
        STATUS_IM2,
        STATUS_IM2 | STATUS_IE,
        true
    ));
    assert!(
        status_write_with_switch_held(STATUS_IM7, STATUS_IM7 | STATUS_IE, true),
        "timer gate"
    );
}

#[test]
fn a_held_thread_switch_opens_no_window_while_both_switching_lines_stay_masked() {
    assert!(
        !status_write_with_switch_held(STATUS_IM2, STATUS_IM2 | STATUS_IE, false),
        "nothing held"
    );
    assert!(
        !status_write_with_switch_held(0, STATUS_IE, true),
        "IM2 and IM7 clear"
    );
    assert!(
        !status_write_with_switch_held(STATUS_IM2, STATUS_IM2, true),
        "IE still clear"
    );
    assert!(
        !status_write_with_switch_held(STATUS_IM2, STATUS_IM2 | STATUS_IE | STATUS_EXL, true),
        "EXL set"
    );
}

#[test]
fn eret_into_an_enabled_context_with_a_thread_switch_held_opens_the_window() {
    SWITCH_HELD.with(|cell| cell.set(true));
    let previous = super::set_held_thread_switch(Some(switch_held));
    let mut ctx = RecompContext::new();
    ctx.cop0_status = STATUS_IE | STATUS_IM2 | STATUS_EXL;
    ctx.cop0_epc = 0xffff_ffff_8000_0300;
    assert_eq!(ctx.exception_return_pc(), 0x8000_0300);
    assert!(super::take_interrupt_window_boundary());
    super::set_held_thread_switch(previous);
}

#[test]
fn mfc0_cause_overlays_live_rcp_interrupt_line_onto_ip2() {
    const CAUSE_IP2: u32 = 1 << 10;
    const OTHER_BITS: u32 = (1 << 31) | (1 << 15) | (0b11 << 8) | (5 << 2);

    // Without a host probe installed, Cause returns its stored bits directly.
    let previous = super::set_rcp_interrupt_line(None);
    let mut ctx = RecompContext::new();
    ctx.cop0_cause = OTHER_BITS | CAUSE_IP2;
    assert_eq!(ctx.read_cop0(13), OTHER_BITS | CAUSE_IP2);
    ctx.cop0_cause = OTHER_BITS;
    assert_eq!(ctx.read_cop0(13), OTHER_BITS);

    // With a live probe active, bit 10 tracks the live RCP line immediately
    // even when ctx.cop0_cause holds the stale opposite IP2 bit.
    IP2_LEVEL.with(|level| level.set(false));
    super::set_rcp_interrupt_line(Some(ip2_level));
    ctx.cop0_cause = OTHER_BITS | CAUSE_IP2;
    assert_eq!(ctx.read_cop0(13), OTHER_BITS);
    assert_eq!(ctx.read_cop0_64(13), u64::from(OTHER_BITS));

    IP2_LEVEL.with(|level| level.set(true));
    ctx.cop0_cause = OTHER_BITS;
    assert_eq!(ctx.read_cop0(13), OTHER_BITS | CAUSE_IP2);
    assert_eq!(ctx.read_cop0_64(13), u64::from(OTHER_BITS | CAUSE_IP2));

    IP2_LEVEL.with(|level| level.set(false));
    assert_eq!(ctx.read_cop0(13), OTHER_BITS);

    super::set_rcp_interrupt_line(previous);
}

#[test]
fn interior_count_reads_include_enclosing_turn_base_without_count_write() {
    let mut ctx = RecompContext::new();
    ctx.synchronize_cop0_timing(1_000, 0, 0);

    // Inside a later turn of a slice (turn_base = 1200, retired = 10),
    // MFC0 Count must advance by (1200 + 10) / 2 = 605 ticks, not 5.
    let read = super::with_mmio_turn(1_200, || ctx.read_cop0_count_interior(10));
    assert_eq!(read, 1_605);

    // Writing Compare = read - 1 in the same turn records slice-relative cycle
    // 1200 + 12 = 1212 so both Count and Compare share one timeline.
    super::with_mmio_turn(1_200, || {
        ctx.write_cop0_64_interior(11, u64::from(read - 1), 12);
    });
    assert_eq!(
        ctx.take_cop0_timing_writes_with_cycles(),
        (
            None,
            Some(super::CompareWrite {
                value: 1_604,
                cycles: 1_212,
            }),
        )
    );
}

#[test]
fn unaligned_stores_to_rdram_config_bus_route_to_mmio_without_fault() {
    thread_local! {
        static WRITES: std::cell::RefCell<Vec<(u64, u32)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    fn record_rdram_reg_write(vaddr: u64, value: u32) -> bool {
        let physical = vaddr as u32 & 0x1fff_ffff;
        if (0x03f0_0000..=0x03ff_ffff).contains(&physical) {
            WRITES.with(|w| w.borrow_mut().push((vaddr, value)));
            return true;
        }
        false
    }

    WRITES.with(|w| w.borrow_mut().clear());
    let previous = super::set_mmio_hooks(None, Some(record_rdram_reg_write));
    let mut storage = [0u8; 64];
    let mut mem = Rdram::new(&mut storage);

    let base = 0xffff_ffff_a3f0_0020u64;
    // Exact nemu64-test RDRAM register store-width offset (0x03F00025).
    mem.try_store_wl_reg(base + 5, 0x1122_3344_5566_7788)
        .unwrap();
    mem.try_store_wr(base + 5, 0x5566_7788).unwrap();
    mem.try_store_dl(base + 1, 0x1122_3344_5566_7788).unwrap();
    mem.try_store_dr(base + 5, 0x1122_3344_5566_7788).unwrap();

    let recorded = WRITES.with(|w| w.borrow().clone());
    assert_eq!(
        recorded,
        vec![
            (base + 4, 0x4455_6677),
            (base + 4, 0x7788_0000),
            (base, 0x0011_2233),
            (base + 4, 0x4455_6677),
            (base, 0x3344_5566),
            (base + 4, 0x7788_0000),
        ]
    );

    super::set_mmio_hooks(previous.0, previous.1);
}

#[test]
fn mi_repeat_swl_swr_sdl_sdr_follow_vr4300_sysad_bus_transactions() {
    thread_local! {
        static NEXT_REPEAT: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
    }
    fn take_repeat() -> Option<u8> {
        NEXT_REPEAT.with(|slot| slot.take())
    }
    fn passthrough_mmio(_: u64, _: u32) -> bool {
        false
    }

    let previous_mmio = super::set_mmio_hooks(None, Some(passthrough_mmio));
    super::set_mi_repeat_hook(take_repeat);

    let mut storage = [0u8; 64];
    let mut mem = Rdram::new(&mut storage);
    let cached = crate::RDRAM_VBASE;
    let uncached = 0xffff_ffff_a000_0000u64;
    let init_words = |mem: &mut Rdram<'_>| {
        for i in 0..8u64 {
            mem.store_w(cached + i * 4, 0x1112_1314);
        }
    };

    // SWL offset 1, repeat_count 4 (5 bytes), 64-bit source 0x1122334455667788:
    // bus word is (val >> 8) as u32 = 0x44556677, so byte 4 repeats 0x44.
    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(5)));
    mem.store_wl_reg(uncached + 1, 0x1122_3344_5566_7788);
    assert_eq!(mem.load_w(cached) as u32, 0x1155_6677);
    assert_eq!(mem.load_w(cached + 4) as u32, 0x4412_1314);
    assert_eq!(NEXT_REPEAT.with(|slot| slot.get()), None);

    // SWR offset 1, repeat_count 5 (6 bytes): bus word 0x77880000 repeats across bytes 0..6.
    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(6)));
    mem.store_wr(uncached + 1, 0x5566_7788);
    assert_eq!(mem.load_w(cached) as u32, 0x7788_0000);
    assert_eq!(mem.load_w(cached + 4) as u32, 0x7788_1314);
    assert_eq!(NEXT_REPEAT.with(|slot| slot.get()), None);

    // SDL offset 1, repeat_count 0 (1 byte): word 0 consumes the empty repeat
    // (start=1, end=1), and word 1 commits normally as 0x44556677.
    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(1)));
    mem.store_dl(uncached + 1, 0x1122_3344_5566_7788);
    assert_eq!(mem.load_w(cached) as u32, 0x1112_1314);
    assert_eq!(mem.load_w(cached + 4) as u32, 0x4455_6677);
    assert_eq!(NEXT_REPEAT.with(|slot| slot.get()), None);

    // SDR offset 4, repeat_count 0 (1 byte): word 0 consumes repeat (byte 0 = 0x44),
    // and word 1 commits partial SWR normally (byte 4 = 0x88).
    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(1)));
    mem.store_dr(uncached + 4, 0x1122_3344_5566_7788);
    assert_eq!(mem.load_w(cached) as u32, 0x4412_1314);
    assert_eq!(mem.load_w(cached + 4) as u32, 0x8812_1314);
    assert_eq!(NEXT_REPEAT.with(|slot| slot.get()), None);

    super::set_mi_repeat_hook(|| None);
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
}

#[test]
fn unaligned_stores_to_rdram_config_bus_route_to_mmio_even_when_sparsely_backed() {
    thread_local! {
        static WRITES: std::cell::RefCell<Vec<(u64, u32)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    fn read_sentinel_rdram_reg(vaddr: u64) -> Option<u32> {
        let physical = vaddr as u32 & 0x1fff_ffff;
        (0x03f0_0000..=0x03ff_ffff)
            .contains(&physical)
            .then_some(0xAAAA_AAAA)
    }
    fn record_rdram_reg_write(vaddr: u64, value: u32) -> bool {
        let physical = vaddr as u32 & 0x1fff_ffff;
        if (0x03f0_0000..=0x03ff_ffff).contains(&physical) {
            WRITES.with(|w| w.borrow_mut().push((vaddr, value)));
            return true;
        }
        false
    }

    WRITES.with(|w| w.borrow_mut().clear());
    let previous =
        super::set_mmio_hooks(Some(read_sentinel_rdram_reg), Some(record_rdram_reg_write));
    // Full sparse allocation covering KSEG1 0xA3F0_0000 (backing offset 0x23F0_0000),
    // matching fn64-boot-harness / fn64-shell's live runner backing window.
    let mut sparse = vec![0u8; 0x2400_0000];
    let mut mem = Rdram::new(&mut sparse);

    let base = 0xffff_ffff_a3f0_0020u64;
    // Before B1: word_backed(0xA3F00020) was true on sparse backing, causing
    // SWL at +1 to read 0xAAAAAAAA and merge old register bits (0xAA556677
    // instead of 0x44556677), and SDL/SDR to write low word before high word.
    mem.try_store_wl_reg(base + 1, 0x1122_3344_5566_7788)
        .unwrap();
    mem.try_store_wr(base + 1, 0x5566_7788).unwrap();
    mem.try_store_dl(base + 1, 0x1122_3344_5566_7788).unwrap();
    mem.try_store_dr(base + 5, 0x1122_3344_5566_7788).unwrap();

    // Direct unchecked paths must obey the exact same RDRAM-config-first order.
    mem.store_wl_reg(base + 5, 0x1122_3344_5566_7788);
    mem.store_wr(base + 5, 0x5566_7788);
    mem.store_dl(base + 1, 0x1122_3344_5566_7788);
    mem.store_dr(base + 5, 0x1122_3344_5566_7788);

    let recorded = WRITES.with(|w| w.borrow().clone());
    assert_eq!(
        recorded,
        vec![
            // Checked paths: exact shifted bus words in high-then-low order.
            (base, 0x4455_6677),
            (base, 0x7788_0000),
            (base, 0x0011_2233),
            (base + 4, 0x4455_6677),
            (base, 0x3344_5566),
            (base + 4, 0x7788_0000),
            // Unchecked paths.
            (base + 4, 0x4455_6677),
            (base + 4, 0x7788_0000),
            (base, 0x0011_2233),
            (base + 4, 0x4455_6677),
            (base, 0x3344_5566),
            (base + 4, 0x7788_0000),
        ]
    );

    super::set_mmio_hooks(previous.0, previous.1);
}

#[test]
fn cached_tlb_merge_stores_do_not_consume_mi_repeat_while_uncached_tlb_stores_do() {
    thread_local! {
        static NEXT_REPEAT: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
    }
    fn take_repeat() -> Option<u8> {
        NEXT_REPEAT.with(|slot| slot.take())
    }
    fn passthrough_mmio(_: u64, _: u32) -> bool {
        false
    }

    let previous_mmio = super::set_mmio_hooks(None, Some(passthrough_mmio));
    super::set_mi_repeat_hook(take_repeat);

    let mut ctx = RecompContext::new();
    // Map VPN 0x0001_0000 -> physical page 0 with EntryLo.C = 3 (cached, D=1, V=1, G=1),
    // and VPN 0x0001_2000 -> physical page 0 with EntryLo.C = 2 (uncached, D=1, V=1, G=1).
    let cached_lo0 = (3 << 3) | 0b111; // PFN=0, C=3 (cached), D=1, V=1, G=1
    let uncached_lo0 = (2 << 3) | 0b111; // PFN=0, C=2 (uncached), D=1, V=1, G=1
    ctx.write_cop0(5, 0); // 4 KiB pages
    ctx.write_cop0(0, 0);
    ctx.write_cop0_64(10, 0x0001_0000);
    ctx.write_cop0(2, cached_lo0);
    ctx.write_cop0(3, 0b001); // G=1 so entry is global
    ctx.tlbwi_record();

    ctx.write_cop0(0, 1);
    ctx.write_cop0_64(10, 0x0001_2000);
    ctx.write_cop0(2, uncached_lo0);
    ctx.write_cop0(3, 0b001);
    ctx.tlbwi_record();

    let mut storage = [0u8; 64];
    let mut mem = Rdram::new(&mut storage);
    let cached_va = 0x0001_0000u64;
    let uncached_va = 0x0001_2000u64;
    let init_words = |mem: &mut Rdram<'_>| {
        for i in 0..8u64 {
            mem.store_w(crate::RDRAM_VBASE + i * 4, 0x1112_1314);
        }
    };

    // Cached TLB (EntryLo.C = 3): SWL/SWR/SDL/SDR must NOT consume MI Repeat
    // and must NOT overwrite adjacent words.
    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(8)));
    mem.try_store_wl_translated(&ctx, cached_va + 1, 0x1122_3344_5566_7788)
        .unwrap();
    assert_eq!(NEXT_REPEAT.with(|slot| slot.get()), Some(8), "cached TLB SWL consumed MI Repeat");
    assert_eq!(mem.load_w(crate::RDRAM_VBASE) as u32, 0x1155_6677);
    assert_eq!(mem.load_w(crate::RDRAM_VBASE + 4) as u32, 0x1112_1314);

    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(8)));
    mem.try_store_wr_translated(&ctx, cached_va + 1, 0x5566_7788)
        .unwrap();
    assert_eq!(NEXT_REPEAT.with(|slot| slot.get()), Some(8), "cached TLB SWR consumed MI Repeat");
    assert_eq!(mem.load_w(crate::RDRAM_VBASE) as u32, 0x7788_1314);
    assert_eq!(mem.load_w(crate::RDRAM_VBASE + 4) as u32, 0x1112_1314);

    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(16)));
    mem.try_store_dl_translated(&ctx, cached_va + 1, 0x1122_3344_5566_7788)
        .unwrap();
    assert_eq!(NEXT_REPEAT.with(|slot| slot.get()), Some(16), "cached TLB SDL consumed MI Repeat");
    assert_eq!(mem.load_w(crate::RDRAM_VBASE) as u32, 0x1111_2233);
    assert_eq!(mem.load_w(crate::RDRAM_VBASE + 4) as u32, 0x4455_6677);
    assert_eq!(mem.load_w(crate::RDRAM_VBASE + 8) as u32, 0x1112_1314);

    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(16)));
    mem.try_store_dr_translated(&ctx, cached_va + 4, 0x1122_3344_5566_7788)
        .unwrap();
    assert_eq!(NEXT_REPEAT.with(|slot| slot.get()), Some(16), "cached TLB SDR consumed MI Repeat");
    assert_eq!(mem.load_w(crate::RDRAM_VBASE) as u32, 0x4455_6677);
    assert_eq!(mem.load_w(crate::RDRAM_VBASE + 4) as u32, 0x8812_1314);
    assert_eq!(mem.load_w(crate::RDRAM_VBASE + 8) as u32, 0x1112_1314);

    // Uncached TLB (EntryLo.C = 2): SWL DOES consume MI Repeat and repeats across word 1.
    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(5)));
    mem.try_store_wl_translated(&ctx, uncached_va + 1, 0x1122_3344_5566_7788)
        .unwrap();
    assert_eq!(NEXT_REPEAT.with(|slot| slot.get()), None, "uncached TLB SWL must consume MI Repeat");
    assert_eq!(mem.load_w(crate::RDRAM_VBASE) as u32, 0x1155_6677);
    assert_eq!(mem.load_w(crate::RDRAM_VBASE + 4) as u32, 0x4412_1314);

    super::set_mi_repeat_hook(|| None);
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
}

#[test]
fn erl_32bit_store_with_xkphys_upper_bits_stays_uncached_and_consumes_mi_repeat() {
    thread_local! {
        static NEXT_REPEAT: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
    }
    fn take_repeat() -> Option<u8> {
        NEXT_REPEAT.with(|slot| slot.take())
    }
    fn passthrough_mmio(_: u64, _: u32) -> bool {
        false
    }

    let previous_mmio = super::set_mmio_hooks(None, Some(passthrough_mmio));
    super::set_mi_repeat_hook(take_repeat);

    let mut storage = [0u8; 64];
    let mut mem = Rdram::new(&mut storage);
    let init_words = |mem: &mut Rdram<'_>| {
        for i in 0..8u64 {
            mem.store_w(crate::RDRAM_VBASE + i * 4, 0x1112_1314);
        }
    };

    let va = 0x9800_0000_0000_0001u64;
    let mut ctx = RecompContext::new();

    // ERL=1, KX=0: 32-bit kernel mode ignores upper bits and maps low 2 GiB
    // unmapped + uncached (KSEG1), so SWL must consume MI Repeat.
    ctx.cop0_status = 1 << 2; // ERL=1, KX=0
    assert_eq!(
        mem.span_address(&ctx, va, DataAccessKind::Store, 1, true),
        Some(0xffff_ffff_a000_0001),
        "ERL=1, KX=0 must resolve to uncached KSEG1 regardless of upper bits"
    );
    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(5)));
    mem.try_store_wl_translated(&ctx, va, 0x1122_3344_5566_7788)
        .unwrap();
    assert_eq!(
        NEXT_REPEAT.with(|slot| slot.get()),
        None,
        "ERL=1, KX=0 SWL must consume MI Repeat"
    );
    assert_eq!(mem.load_w(crate::RDRAM_VBASE) as u32, 0x1155_6677);
    assert_eq!(mem.load_w(crate::RDRAM_VBASE + 4) as u32, 0x4412_1314);

    // ERL=1, KX=1: 64-bit kernel mode decodes VA[63:62]==10 as XKPHYS with
    // VA[61:59]==3 (cached), so KSEG0 is used and MI Repeat is NOT consumed.
    ctx.cop0_status = (1 << 7) | (1 << 2); // KX=1, ERL=1
    assert_eq!(
        mem.span_address(&ctx, va, DataAccessKind::Store, 1, true),
        Some(0xffff_ffff_8000_0001),
        "KX=1 cached XKPHYS (VA[61:59]=3) must resolve to KSEG0"
    );
    init_words(&mut mem);
    NEXT_REPEAT.with(|slot| slot.set(Some(5)));
    mem.try_store_wl_translated(&ctx, va, 0x1122_3344_5566_7788)
        .unwrap();
    assert_eq!(
        NEXT_REPEAT.with(|slot| slot.get()),
        Some(5),
        "KX=1 cached XKPHYS SWL must not consume MI Repeat"
    );
    assert_eq!(mem.load_w(crate::RDRAM_VBASE) as u32, 0x1155_6677);
    assert_eq!(mem.load_w(crate::RDRAM_VBASE + 4) as u32, 0x1112_1314);

    super::set_mi_repeat_hook(|| None);
    super::set_mmio_hooks(previous_mmio.0, previous_mmio.1);
}

#[test]
fn interior_cause_tracks_only_matches_after_the_last_acknowledgement() {
    let ip7 = 1 << 15;
    let other = (2 << 28) | (1 << 10) | (3 << 8);
    let previous = super::set_rcp_interrupt_line(Some(|| true));
    for base in [100u32, u32::MAX - 1] {
        for phase in [0, 1] {
            for ahead in -2..=8 {
                let compare = base.wrapping_add_signed(ahead);
                for write_at in 0..=10 {
                    let mut ctx = RecompContext::new();
                    ctx.synchronize_cop0_timing(base, phase, compare);
                    ctx.cop0_cause = (other & !(1 << 10)) | ip7;
                    let mut count = base;
                    let mut pending = true;
                    for cycle in 0..=16 {
                        if cycle != 0 && (cycle + u32::from(phase)) % 2 == 0 {
                            count = count.wrapping_add(1);
                            pending |= count == compare;
                        }
                        if cycle == write_at {
                            ctx.write_cop0_64_interior(11, compare.into(), cycle);
                            pending = false;
                        }
                        assert_eq!(ctx.read_cop0_count_interior(cycle), count);
                        assert_eq!(
                            ctx.read_cop0_cause_interior(cycle),
                            other | if pending { ip7 } else { 0 },
                            "{base:#x}+{ahead}, phase {phase}, write {write_at}, cycle {cycle}"
                        );
                    }
                }
            }
        }
    }
    super::set_rcp_interrupt_line(previous);
}

#[test]
fn interior_cause_accounts_for_turns_and_stalls_once() {
    let mut ctx = RecompContext::new();
    ctx.synchronize_cop0_timing(100, 1, 0);
    super::with_mmio_turn(30, || {
        crate::charge_mmio_stall_cycles(4);
        ctx.write_cop0_64_interior(11, 118, 1);
        ctx.write_cop0_64_interior(11, 121, 2);
    });
    super::with_mmio_turn(34, || {
        crate::charge_cpu_stall_cycles(2);
        assert_eq!(ctx.read_cop0_cause_interior(0), 0);
        assert_eq!(ctx.read_cop0_cause_interior(1), 1 << 15);
        assert_eq!(ctx.read_cop0_count_interior(1), 121);
        ctx.write_cop0_64_interior(11, 121, 1);
        assert_eq!(ctx.read_cop0_cause_interior(100), 0);
    });
    assert_eq!(crate::take_mmio_stall_cycles(), 6);
}

#[test]
fn merge_word_bus_reads_and_sp_writes_use_one_aligned_transaction() {
    MMIO_READ_ADDRESSES.with(|reads| reads.borrow_mut().clear());
    MMIO_WRITES.with(|writes| writes.borrow_mut().clear());
    let old = super::set_mmio_hooks(Some(read_recorded_pattern_mmio), Some(consume_mmio));
    let mut bytes = [0u8; 4];
    let mut mem = Rdram::new(&mut bytes);
    let ctx = RecompContext::new();
    for address in [
        0xffff_ffff_a400_0000,
        0xffff_ffff_a400_1ffc,
        0xffff_ffff_b000_0400,
    ] {
        for offset in 0..4 {
            let at = address + offset;
            let left = 0x81a2_c3e4u32 << (8 * offset);
            let right = (0x81a2_c3e4u32 >> (24 - 8 * offset)) as i32 as i64 as u64;
            assert_eq!(mem.try_load_wl_translated(&ctx, 0, at), Ok(left as i32));
            assert_eq!(mem.try_load_wr_translated(&ctx, 0, at), Ok(right));
            assert_eq!(MMIO_READ_ADDRESSES.with(|r| r.take()), [address; 2]);
        }
    }
    for address in [0xffff_ffff_a400_0000, 0xffff_ffff_a400_1ffc] {
        let rt = 0x1122_3344_5566_7788;
        for offset in 0..4 {
            let at = address + offset;
            let left = (rt >> (8 * offset)) as u32;
            let right = (rt as u32) << (24 - 8 * offset);
            assert_eq!(mem.try_store_wl_translated(&ctx, at, rt), Ok(()));
            assert_eq!(mem.try_store_wr_translated(&ctx, at, rt as u32), Ok(()));
            mem.store_wl_reg(at, rt);
            mem.store_wr(at, rt as u32);
            assert_eq!(
                MMIO_WRITES.with(|w| w.take()),
                [(address, left), (address, right)].repeat(2)
            );
            assert!(MMIO_READ_ADDRESSES.with(|r| r.take()).is_empty());
        }
    }
    assert_eq!(mem.try_store_wl(0x8400_2001, 0x1122_3344), Ok(()));
    assert_eq!(mem.try_store_wr(0x8400_3002, 0x1122_3344), Ok(()));
    assert_eq!(
        MMIO_WRITES.with(|w| w.take()),
        [(0xa400_0000, 0x8111_2233), (0xa400_1000, 0x2233_44e4)]
    );
    assert_eq!(
        MMIO_READ_ADDRESSES.with(|r| r.take()),
        [0xa400_0000, 0xa400_1000]
    );
    super::set_mmio_hooks(old.0, old.1);
    assert_eq!(mem.try_store_wl(0xa400_0000, 42), Err(0xa400_0000));
}

#[test]
fn indirect_transfer_ring_wraparound_preserves_order_and_snapshots() {
    let mut ctx = RecompContext::new();
    for step in 1..=195u32 {
        ctx.r[4] = u64::from(step);
        ctx.hi = u64::from(step) * 3;
        ctx.lo = u64::from(step) * 5;
        ctx.record_indirect_transfer(
            u64::from(step),
            0x8000_0000 + step * 4,
            31,
            0x8001_0000 + step * 4,
            (step % 2 == 0).then_some(0x8000_0008 + step * 4),
        );
        if matches!(step, 1 | 63 | 64 | 65 | 127 | 128 | 130 | 192 | 195) {
            let expected_len = (step as usize).min(64);
            let first = step + 1 - expected_len as u32;
            let fwd: Vec<u32> = ctx
                .recent_indirect_transfers()
                .map(|obs| obs.gprs[4] as u32)
                .collect();
            let rev: Vec<u32> = ctx
                .recent_indirect_transfers()
                .rev()
                .map(|obs| obs.gprs[4] as u32)
                .collect();
            let expected: Vec<u32> = (first..=step).collect();
            assert_eq!(ctx.recent_indirect_transfers().len(), expected_len);
            assert_eq!(fwd, expected);
            assert_eq!(rev, expected.iter().copied().rev().collect::<Vec<_>>());
            if matches!(step, 65 | 130 | 195) {
                let slice: Vec<u32> = ctx
                    .indirect_transfer_observations()
                    .iter()
                    .map(|obs| obs.gprs[4] as u32)
                    .collect();
                assert_eq!(slice, expected);
            }
        }
    }
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[test]
fn mark_external_rdram_pages_only_invalidates_touched_pages() {
    let mut storage = vec![0u8; 0x8000];
    let mem = Rdram::new(&mut storage);
    let stamp_p0 = mem.code_page_stamp(0x0000).unwrap();
    let stamp_p1 = mem.code_page_stamp(0x1000).unwrap();
    let stamp_p2 = mem.code_page_stamp(0x2000).unwrap();
    let stamp_p3 = mem.code_page_stamp(0x3000).unwrap();
    let ext_before = super::external_rdram_writer_epoch();

    // Mark a range spanning pages 1 and 2 (0x1f80..0x2080).
    super::mark_external_rdram_pages(0x1f80, 0x100);

    assert_eq!(super::external_rdram_writer_epoch(), ext_before);
    assert_eq!(mem.code_page_stamp(0x0000).unwrap(), stamp_p0);
    assert_ne!(mem.code_page_stamp(0x1000).unwrap(), stamp_p1);
    assert_ne!(mem.code_page_stamp(0x2000).unwrap(), stamp_p2);
    assert_eq!(mem.code_page_stamp(0x3000).unwrap(), stamp_p3);
}

#[test]
fn guest_write_boundary_bounds_filters_outside_and_resets_on_observer_change() {
    use std::cell::Cell;
    thread_local! {
        static CALLS: Cell<u32> = const { Cell::new(0) };
    }
    fn count_boundary(_event: super::GuestWriteEvent) -> super::GuestWriteBoundary {
        CALLS.with(|c| c.set(c.get() + 1));
        super::GuestWriteBoundary::Continue
    }
    CALLS.with(|c| c.set(0));
    let prev = super::set_guest_write_boundary_observer(Some(count_boundary));
    super::enable_guest_write_boundary_bounds(0x1000, 0x2000);

    let mut storage = vec![0u8; 0x4000];
    let mut mem = Rdram::new(&mut storage);
    mem.store_w(0xffff_ffff_8000_0400, 1);
    mem.store_w(0xffff_ffff_8000_2000, 2);
    assert_eq!(CALLS.with(Cell::get), 0);

    mem.store_w(0xffff_ffff_8000_1ffc, 3);
    assert_eq!(CALLS.with(Cell::get), 1);

    super::update_guest_write_boundary_bounds(0x2000, 0x3000);
    mem.store_w(0xffff_ffff_8000_1ffc, 4);
    assert_eq!(CALLS.with(Cell::get), 1);
    mem.store_w(0xffff_ffff_8000_2000, 5);
    assert_eq!(CALLS.with(Cell::get), 2);

    // Reinstalling observer clears bounded narrowing so all stores call again.
    super::set_guest_write_boundary_observer(Some(count_boundary));
    mem.store_w(0xffff_ffff_8000_0400, 6);
    assert_eq!(CALLS.with(Cell::get), 3);

    super::set_guest_write_boundary_observer(prev);
}

#[test]
fn guest_write_boundary_ranges_skip_gap_pages_between_disjoint_regions() {
    use std::cell::Cell;
    thread_local! {
        static CALLS: Cell<u32> = const { Cell::new(0) };
    }
    fn count_boundary(_: super::GuestWriteEvent) -> super::GuestWriteBoundary {
        CALLS.with(|c| c.set(c.get() + 1));
        super::GuestWriteBoundary::Continue
    }

    CALLS.with(|c| c.set(0));
    let prev = super::set_guest_write_boundary_observer(Some(count_boundary));
    super::update_guest_write_boundary_ranges(&[(0x1000, 0x1800)], &[(0x5000, 0x5800)], true);

    let mut storage = vec![0u8; 0x8000];
    let mut mem = Rdram::new(&mut storage);
    // Stores strictly inside the gap pages (0x2000..0x5000) and outside [0x1000, 0x5800)
    // must skip the indirect boundary observer via the 4 KiB page bitmap.
    mem.store_w(0xffff_ffff_8000_0400, 1);
    mem.store_w(0xffff_ffff_8000_2000, 2);
    mem.store_w(0xffff_ffff_8000_4ffc, 3);
    mem.store_w(0xffff_ffff_8000_6000, 4);
    assert_eq!(CALLS.with(Cell::get), 0);

    // Stores touching either watched page invoke the observer.
    mem.store_w(0xffff_ffff_8000_1000, 5);
    assert_eq!(CALLS.with(Cell::get), 1);
    mem.store_w(0xffff_ffff_8000_5004, 6);
    assert_eq!(CALLS.with(Cell::get), 2);

    // Clearing the second region stops invoking the observer on its pages.
    super::update_guest_write_boundary_ranges(&[(0x1000, 0x1800)], &[], false);
    mem.store_w(0xffff_ffff_8000_5004, 7);
    assert_eq!(CALLS.with(Cell::get), 2);

    super::set_guest_write_boundary_observer(prev);
}

#[test]
fn last_run_used_c_runner_clears_across_dispatches_and_mixed_slices() {
    use crate::{
        BankId, BlockExit, BlockProgram, BlockRun, CatalogBlockProgramV1, CodeBank, ExecutionKey,
        GeneratedBankRunner, GuestPc, HostFunctionCatalogV1, InstructionBudget,
        NoLateHostBindings, ProgramArtifactIdentity,
    };

    const BANK_C: BankId = BankId::new(10);
    const BANK_LEGACY: BankId = BankId::new(11);
    const PC_C: u32 = 0x8000_1000;
    const PC_LEGACY: u32 = 0x8000_2000;

    fn c_like_runner(
        _entry: ExecutionKey,
        _budget: InstructionBudget,
        ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        ctx.provenance.c_runner = true;
        ctx.provenance.turn_used_c_runner = true;
        BlockRun::new(
            BlockExit::Transfer(ExecutionKey::new(BANK_LEGACY, GuestPc::new(PC_LEGACY))),
            1,
        )
    }

    fn legacy_runner(
        _entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        BlockRun::new(
            BlockExit::Checkpoint(ExecutionKey::new(BANK_LEGACY, GuestPc::new(PC_LEGACY))),
            1,
        )
    }

    fn c_only_runner(
        _entry: ExecutionKey,
        _budget: InstructionBudget,
        ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        ctx.provenance.c_runner = true;
        ctx.provenance.turn_used_c_runner = true;
        BlockRun::new(
            BlockExit::Checkpoint(ExecutionKey::new(BANK_C, GuestPc::new(PC_C))),
            1,
        )
    }

    let mut storage = vec![0u8; 0x4000];
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RecompContext::new();
    let hosts = HostFunctionCatalogV1::new(Vec::new()).unwrap();
    let entry_c = ExecutionKey::new(BANK_C, GuestPc::new(PC_C));
    let budget = InstructionBudget::new(8).unwrap();

    // Pure C-shard dispatch reports true.
    let mut pure_c = BlockProgram::new();
    pure_c
        .register(
            CodeBank::new(BANK_C, GuestPc::new(PC_C), vec![0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK_C,
                c_only_runner,
                ProgramArtifactIdentity::new([1; 32]),
            ),
        )
        .unwrap();
    let pure_c = CatalogBlockProgramV1::new(pure_c, entry_c, budget).unwrap();
    ctx.begin_dispatch_c_runner_tracking();
    let _ = pure_c
        .dispatch_exposing_exceptions_at_budget(
            entry_c,
            &hosts,
            &NoLateHostBindings,
            budget,
            &mut ctx,
            &mut mem,
        )
        .unwrap();
    assert!(ctx.last_run_used_c_runner());

    // Starting a new dispatch resets the flag; a mixed C -> legacy slice must report false.
    let mut mixed = BlockProgram::new();
    mixed
        .register(
            CodeBank::new(BANK_C, GuestPc::new(PC_C), vec![0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK_C,
                c_like_runner,
                ProgramArtifactIdentity::new([2; 32]),
            ),
        )
        .unwrap();
    mixed
        .register(
            CodeBank::new(BANK_LEGACY, GuestPc::new(PC_LEGACY), vec![0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK_LEGACY,
                legacy_runner,
                ProgramArtifactIdentity::new([3; 32]),
            ),
        )
        .unwrap();
    let mixed = CatalogBlockProgramV1::new(mixed, entry_c, budget).unwrap();
    ctx.begin_dispatch_c_runner_tracking();
    assert!(!ctx.last_run_used_c_runner());
    let _ = mixed
        .dispatch_exposing_exceptions_at_budget(
            entry_c,
            &hosts,
            &NoLateHostBindings,
            budget,
            &mut ctx,
            &mut mem,
        )
        .unwrap();
    assert!(
        !ctx.last_run_used_c_runner(),
        "mixed C + legacy dispatch must not skip external RDRAM writer notification"
    );
}
