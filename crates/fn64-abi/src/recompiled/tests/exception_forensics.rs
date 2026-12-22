use super::guest_exception::{child_output, CHILD};
use super::*;

const BASE: u64 = 0xffff_ffff_8000_0000;
const STATUS_EXL: u32 = 1 << 1;
const STATUS_CU1: u32 = 1 << 29;
const FCSR_ENABLE_DIVIDE_BY_ZERO: u32 = 1 << 10;
const FCSR_CAUSE_DIVIDE_BY_ZERO: u32 = 1 << 15;
const RDRAM_BYTES: usize = 0x1_0000;

const SW_R5_2_R4: u32 = 0xac85_0002;
const SW_R5_4_R4: u32 = 0xac85_0004;
const BEQ_R0_R0_2: u32 = 0x1000_0002;
const ADD_R3_R5_R6: u32 = 0x00a6_1820;
const DIV_S_F4_F12_F14: u32 = 0x460e_6103;
const DIV_D_F5_F13_F15: u32 = 0x462f_6943;

/// Loads `words` at `INSTALL_PC` and runs them through the interpreter lane,
/// under the guard every live dispatch holds.
fn execute(words: &[u32], ctx: &mut RsContext, mem: &mut Rdram<'_>) -> BlockRun {
    for (index, &word) in words.iter().enumerate() {
        mem.store_w(BASE | u64::from(INSTALL_PC.get() + 4 * index as u32), word);
    }
    let mut catalog = CodeCatalog::new();
    catalog
        .register(CodeBank::new(INSTALL_BANK, INSTALL_PC, words.to_vec()).unwrap())
        .unwrap();
    let _guard = super::super::execution::TranslatedDispatchGuard::enter();
    run_bank(
        &catalog,
        INSTALL_BANK,
        ExecutionKey::new(INSTALL_BANK, INSTALL_PC),
        InstructionBudget::new(words.len() as u32).unwrap(),
        ctx,
        mem,
    )
    .unwrap()
}

/// Executes `words` to their fault and enters it plainly and observed. Both
/// must leave the same guest context, and observing must not touch RDRAM.
fn fault_and_enter(words: &[u32], mut ctx: RsContext, bytes: &mut [u8]) {
    let mut mem = Rdram::new(bytes);
    let run = execute(words, &mut ctx, &mut mem);
    let BlockExit::Fault(fault) = run.exit else {
        panic!("expected a fault, got {:?}", run.exit);
    };
    let before = mem.as_slice().to_vec();
    let mut plain = ctx.clone();
    let vector = fault.enter_exception(&mut plain);
    assert_eq!(
        super::super::enter_guest_exception(fault, &mut ctx, &mem),
        vector
    );
    assert_eq!(ctx.evidence_snapshot_v1(), plain.evidence_snapshot_v1());
    assert_eq!(mem.as_slice(), before);
}

fn fpu_context(fr: bool, fgrs: &[(usize, u64)]) -> RsContext {
    let mut ctx = RsContext::new();
    ctx.cop0_status = STATUS_CU1 | if fr { STATUS_FR } else { 0 };
    let mut words = [0u64; 32];
    for &(index, value) in fgrs {
        words[index] = value;
    }
    ctx.replace_physical_fgr_state(PhysicalFgrState::from_words(words));
    ctx.write_fcr(31, FCSR_ENABLE_DIVIDE_BY_ZERO);
    ctx
}

#[test]
fn exception_samples_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    fn64_diag::arm();
    let mut bytes = vec![0u8; RDRAM_BYTES];

    let mut store = RsContext::new();
    store.set_r(4, BASE | 0x400);
    store.set_r(5, 0x0123_4567_89ab_cdef);
    fault_and_enter(&[SW_R5_2_R4], store.clone(), &mut bytes);
    // Same EPC, second hit: counted, not sampled again.
    fault_and_enter(&[SW_R5_2_R4], store.clone(), &mut bytes);

    // Delay slot, inside a handler: EPC names the branch, the word is the
    // store after it, and CP0 EPC keeps the outer exception's.
    let mut nested = store.clone();
    nested.cop0_status |= STATUS_EXL;
    nested.cop0_epc = 0x8000_2000;
    fault_and_enter(&[0, BEQ_R0_R0_2, SW_R5_2_R4], nested, &mut bytes);

    let mut overflow = RsContext::new();
    overflow.set_r(5, 0x7fff_ffff);
    overflow.set_r(6, 1);
    fault_and_enter(&[ADD_R3_R5_R6], overflow, &mut bytes);

    // Upper halves differ from the pair partner, so a view that mixes the FR
    // modes prints a different value.
    fault_and_enter(
        &[DIV_S_F4_F12_F14],
        fpu_context(
            false,
            &[(12, 0xaaaa_aaaa_3f80_0000), (13, 0xbbbb_bbbb_3ff0_0000)],
        ),
        &mut bytes,
    );
    fault_and_enter(
        &[0, DIV_D_F5_F13_F15],
        fpu_context(true, &[(13, 0x4000_0000_0000_0000)]),
        &mut bytes,
    );

    // CU1 clear: routine lazy-FPU fault, counted but never sampled.
    let mut unusable = RsContext::new();
    unusable.cop0_status = 0;
    fault_and_enter(&[DIV_S_F4_F12_F14], unusable, &mut bytes);

    // A fetch fault has no instruction word to read.
    let fetch = CpuFault::instruction_address_error(ExecutionKey::new(
        INSTALL_BANK,
        GuestPc::new(0x8000_1002),
    ));
    super::super::enter_guest_exception(fetch, &mut RsContext::new(), &Rdram::new(&mut bytes));

    for entry in fn64_diag::snapshot() {
        println!("\nROW {} {}", entry.id, entry.count);
    }
}

#[test]
fn non_routine_exceptions_sample_word_status_fcsr_and_operands_once_per_site() {
    let (stdout, _) = child_output("exception_forensics::exception_samples_child", &[]);
    let rows: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.split_once("ROW ").map(|(_, row)| row))
        .collect();
    let samples: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.strip_prefix("exc.sample:"))
        .collect();
    let default_status = RsContext::new().cop0_status;
    let fcsr = FCSR_ENABLE_DIVIDE_BY_ZERO | FCSR_CAUSE_DIVIDE_BY_ZERO;
    let mut expected = [
        format!("code=00000005 exc=AdES epc=80007000 bd=0 exl=0 cp0_epc=80007000 status={default_status:08x} fr=0 fcsr=00000000 badvaddr=ffffffff80000402 word=ac850002 rs=r4:ffffffff80000400 rt=r5:0123456789abcdef 1"),
        format!("code=00000005 exc=AdES epc=80007004 bd=1 exl=1 cp0_epc=80002000 status={:08x} fr=0 fcsr=00000000 badvaddr=ffffffff80000402 word=ac850002 rs=r4:ffffffff80000400 rt=r5:0123456789abcdef 1", default_status | STATUS_EXL),
        format!("code=0000000c exc=Ov epc=80007000 bd=0 exl=0 cp0_epc=80007000 status={default_status:08x} fr=0 fcsr=00000000 badvaddr=none word=00a61820 rs=r5:000000007fffffff rt=r6:0000000000000001 1"),
        format!("code=0000000f exc=FPE epc=80007000 bd=0 exl=0 cp0_epc=80007000 status={STATUS_CU1:08x} fr=0 fcsr={fcsr:08x} badvaddr=none word=460e6103 fs=f12:slot=aaaaaaaa3f800000:s=3f800000(1.0):d=3ff000003f800000({:?}) ft=f14:slot=0000000000000000:s=00000000(0.0):d=0000000000000000(0.0) 1", f64::from_bits(0x3ff0_0000_3f80_0000)),
        format!("code=0000000f exc=FPE epc=80007004 bd=0 exl=0 cp0_epc=80007004 status={:08x} fr=1 fcsr={fcsr:08x} badvaddr=none word=462f6943 fs=f13:slot=4000000000000000:s=00000000(0.0):d=4000000000000000(2.0) ft=f15:slot=0000000000000000:s=00000000(0.0):d=0000000000000000(0.0) 1", STATUS_CU1 | STATUS_FR),
        format!("code=00000004 exc=AdEL epc=80001002 bd=0 exl=0 cp0_epc=80001002 status={default_status:08x} fr=0 fcsr=00000000 badvaddr=ffffffff80001002 word=unavailable 1"),
    ];
    expected.sort();
    assert_eq!(samples, expected);
    assert!(rows.contains(&"exc:0000000b 1"), "CpU still counts: {rows:?}");
    assert!(rows.contains(&"exc.epc:00000005:80007000 2"), "{rows:?}");
}

/// Everything the guest can see after the vector-write scenario.
fn vector_write_scenario() -> (Vec<BlockRun>, String, Vec<u8>) {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let mut rom = vec![0u8; 0x1000];
    rom[..8].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0x11, 0x22, 0x33, 0x44]);
    crate::load_rom(rom);
    let mut bytes = vec![0u8; RDRAM_BYTES];
    let (pointer, length) = (bytes.as_mut_ptr(), bytes.len());
    unsafe { crate::register_process_rdram(pointer, length) };

    let mut runs = Vec::new();
    let mut ctx = RsContext::new();
    ctx.set_r(5, 0x3c1a_8003);
    ctx.set_r(4, BASE | 0x180);
    runs.push(execute(&[0, SW_R5_4_R4, 0], &mut ctx, &mut Rdram::new(&mut bytes)));
    ctx.set_r(5, 0x275a_1234);
    runs.push(execute(
        &[BEQ_R0_R0_2, SW_R5_4_R4, 0],
        &mut ctx,
        &mut Rdram::new(&mut bytes),
    ));
    // The first byte past the region.
    ctx.set_r(4, BASE | 0x1fc);
    runs.push(execute(&[SW_R5_4_R4], &mut ctx, &mut Rdram::new(&mut bytes)));

    // One real exception, so later writes are stamped after it.
    ctx.set_r(4, BASE | 0x400);
    let faulted = execute(&[SW_R5_2_R4], &mut ctx, &mut Rdram::new(&mut bytes));
    let BlockExit::Fault(fault) = faulted.exit else {
        panic!("expected a fault, got {:?}", faulted.exit);
    };
    super::super::enter_guest_exception(fault, &mut ctx, &Rdram::new(&mut bytes));
    runs.push(faulted);

    // A raw PI DMA over the general vector.
    assert!(crate::pi::write_raw_mmio_word(BASE | 0x2460_0000, 0x0000_0180));
    assert!(crate::pi::write_raw_mmio_word(BASE | 0x2460_0004, 0x1000_0000));
    assert!(crate::pi::write_raw_mmio_word(BASE | 0x2460_000c, 7));
    crate::advance_virtual_time(crate::next_device_deadline().expect("raw PI DMA deadline"));

    // A renderer copyback that declares itself, then a writer that does not.
    let poke = |bytes: &mut [u8], at: u32, value: u8| {
        fn64_runtime::RdramViewMut::from_storage(bytes).write_u8(RdramAddr::from_offset(at), value);
    };
    poke(&mut bytes, 0x100, 0x77);
    fn64_cpu_runtime::notify_rdp_renderer_write(0x100, 1);
    poke(&mut bytes, 0x188, 0x99);
    super::super::enter_guest_exception(fault, &mut ctx, &Rdram::new(&mut bytes));

    // Host code storing through the guest accessors.
    Rdram::new(&mut bytes).store_h(BASE | 0x82, 0xabcd);

    (runs, format!("{:?}", ctx.evidence_snapshot_v1()), bytes)
}

#[test]
fn vector_writes_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    let (runs, context, bytes) = vector_write_scenario();
    let digest = sha2::Sha256::digest(&bytes);
    println!(
        "\nGUEST {runs:?} {context} {digest:x?} time={} epoch={:?}",
        crate::sim_time(),
        fn64_cpu_runtime::guest_write_epoch()
    );
    println!("\nRECORD {}", fn64_diag::snapshot_json());
}

fn marked<'a>(stdout: &'a str, marker: &str) -> &'a str {
    stdout
        .lines()
        .find_map(|line| line.split_once(marker).map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("no {marker} line in {stdout}"))
}

#[test]
fn vector_watch_names_each_writer_and_changes_nothing_the_guest_sees() {
    const CHILD_TEST: &str = "exception_forensics::vector_writes_child";
    let (off, _) = child_output(CHILD_TEST, &[]);
    let (on, _) = child_output(CHILD_TEST, &[("FN64_EXC_VECTOR_WATCH", "1")]);
    assert_eq!(marked(&off, "GUEST "), marked(&on, "GUEST "));
    assert!(!marked(&off, "RECORD ").contains("exception_forensics"));

    let record = marked(&on, "RECORD ");
    let (_, section) = record
        .split_once("\"exception_forensics\":{\"vector_writes\":")
        .expect("armed section");
    let first = [
        r#"{"seq":1,"guest_exceptions_before":0,"writer":"cpu_store","physical":"00000184","len":4,"first_bytes":"3c1a8003","pc":"80007004","thread":null}"#,
        r#"{"seq":2,"guest_exceptions_before":0,"writer":"cpu_store","physical":"00000184","len":4,"first_bytes":"275a1234","pc":"80007004","thread":null}"#,
        r#"{"seq":3,"guest_exceptions_before":1,"writer":"pi_dma","physical":"00000180","len":8,"first_bytes":"deadbeef","thread":null}"#,
        r#"{"seq":4,"guest_exceptions_before":1,"writer":"rdp_write","physical":"00000100","len":1,"first_bytes":"77","thread":null}"#,
        r#"{"seq":5,"guest_exceptions_before":1,"writer":"undeclared","physical":"00000188","len":1,"first_bytes":"99","thread":null}"#,
        r#"{"seq":6,"guest_exceptions_before":2,"writer":"cpu_store","physical":"00000082","len":2,"first_bytes":"abcd","pc":null,"host_helper":true,"thread":null}"#,
    ];
    assert!(
        section.starts_with(&format!(
            "{{\"cap\":16,\"total\":6,\"first\":[{}],\"last_by_word\":[",
            first.join(",")
        )),
        "{section}"
    );
    assert!(
        section.contains(r#"{"at":"00000184","word":"11223344","seq":3,"#),
        "the word at 0x184 names its last writer: {section}"
    );
}

#[test]
fn vector_watch_keeps_the_last_writer_past_the_cap() {
    let (on, _) = child_output(
        "exception_forensics::vector_writes_child",
        &[("FN64_EXC_VECTOR_WATCH", "2")],
    );
    let record = marked(&on, "RECORD ");
    assert!(record.contains(r#""cap":2,"total":6,"#), "{record}");
    assert!(
        record.contains(r#"{"at":"00000184","word":"11223344","seq":3,"#),
        "{record}"
    );
}

fn poke_words(bytes: &mut [u8], words: &[(u32, u32)]) {
    let mut view = fn64_runtime::RdramViewMut::from_storage(bytes);
    for &(at, word) in words {
        view.write_u32(RdramAddr::from_offset(at), word);
    }
}

/// A canonical program whose bank covers, and so watches, the vector region.
fn install_vector_bank() -> CanonicalLiveBlockProgramV1 {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let entry = GuestPc::new(0x8000_0000);
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(INSTALL_BANK, entry, vec![0; 0x80]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                INSTALL_BANK,
                install_test_runner,
                ProgramArtifactIdentity::new([0xe1; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(INSTALL_BANK, entry),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe2; 32]),
    );
    set_catalog_block_program(install, RDRAM_BYTES)
}

/// Each writer commits several disjoint vector ranges, then notifies them.
#[test]
fn batched_vector_writes_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    let live = install_vector_bank();
    let mut bytes = vec![0u8; RDRAM_BYTES];
    let (pointer, length) = (bytes.as_mut_ptr(), bytes.len());
    unsafe { super::super::exception_forensics::arm_vector_watch(pointer, length, 16) };

    crate::ACTIVE_THREAD_ID.with(|id| id.set(Some(9)));
    let (transaction, _) = live.begin_host_abi_transaction(
        GuestPc::new(0x8000_0000),
        ExecutionKey::new(INSTALL_BANK, GuestPc::new(0x8000_0000)),
        &Rdram::new(&mut bytes),
    );
    poke_words(
        &mut bytes,
        &[
            (0x000, 0x1111_1111),
            (0x080, 0x2222_2222),
            (0x180, 0x3333_3333),
            (0x184, 0x4444_4444),
        ],
    );
    live.finish_host_abi_transaction(transaction, &Rdram::new(&mut bytes));
    crate::ACTIVE_THREAD_ID.with(|id| id.set(None));

    super::super::track_rdp_renderer_mutation(&mut bytes, |bytes| {
        poke_words(bytes, &[(0x100, 0x5555_5555), (0x188, 0x6666_6666)]);
    });

    // 0x10c is in no declared range, so it must still be reported.
    poke_words(
        &mut bytes,
        &[(0x084, 0x7777_7777), (0x10c, 0x8888_8888), (0x18c, 0x9999_9999)],
    );
    crate::task_dispatch::commit_rsp_rdram_writes(
        crate::task_dispatch::RspWriterCommitSourceV1::Interpreter {
            owner: crate::task_dispatch::RspInterpreterOwner::RawKick {
                admission_generation: crate::task_dispatch::RspTaskAdmissionGeneration::first(),
            },
        },
        &[(0x84, 0x88), (0x18c, 0x190)],
    );

    // The batch is over: a change to a range it declared is undeclared again.
    poke_words(&mut bytes, &[(0x18c, 0xaaaa_aaaa)]);
    fn64_cpu_runtime::notify_pi_dma_write(0x40, 4);
    println!("\nRECORD {}", fn64_diag::snapshot_json());
}

/// With no canonical program the tracker diffs the registered write ranges.
/// It must notify the same ranges in the same order, watched or not.
#[test]
fn fallback_tracker_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    thread_local! {
        static NOTIFIED: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
    }
    with_host(|host| *host = crate::HostState::default());
    EXECUTABLE_WRITE_RANGES.with(|ranges| ranges.borrow_mut().extend([(0, 0x200)]));
    fn64_cpu_runtime::set_write_observer(Some(|event| {
        NOTIFIED.with(|notified| notified.borrow_mut().push(event.range()));
    }));
    let mut bytes = vec![0u8; RDRAM_BYTES];
    let (pointer, length) = (bytes.as_mut_ptr(), bytes.len());
    for (watched, word) in [(false, 0x1111_1111), (true, 0x2222_2222)] {
        if watched {
            unsafe { super::super::exception_forensics::arm_vector_watch(pointer, length, 16) };
        }
        super::super::track_rdp_renderer_mutation(&mut bytes, |bytes| {
            poke_words(bytes, &[(0x100, word), (0x184, word)]);
        });
        assert_eq!(NOTIFIED.with(RefCell::take), [(0x100, 4), (0x184, 4)]);
    }
    println!("\nRECORD {}", fn64_diag::snapshot_json());
}

#[test]
fn the_fallback_tracker_batches_only_for_the_watch() {
    let (stdout, _) = child_output("exception_forensics::fallback_tracker_child", &[]);
    let record = marked(&stdout, "RECORD ");
    assert!(record.contains(r#""total":2,"first":[{"seq":1,"#), "{record}");
    assert!(!record.contains("undeclared"), "{record}");
}

#[test]
fn a_batch_of_vector_writes_is_reconciled_as_a_whole() {
    let (stdout, _) = child_output("exception_forensics::batched_vector_writes_child", &[]);
    let record = marked(&stdout, "RECORD ");
    let row = |seq: u32, writer: &str, at: u32, len: u32, first: &str, thread: &str| {
        format!(
            r#""seq":{seq},"guest_exceptions_before":0,"writer":"{writer}","physical":"{at:08x}","len":{len},"first_bytes":"{first}","thread":{thread}}}"#
        )
    };
    let rows = [
        row(1, "host_abi", 0x000, 4, "11111111", "9"),
        row(2, "host_abi", 0x080, 4, "22222222", "9"),
        row(3, "host_abi", 0x180, 8, "33333333", "9"),
        row(4, "rdp_write", 0x100, 4, "55555555", "null"),
        row(5, "rdp_write", 0x188, 4, "66666666", "null"),
        row(6, "undeclared", 0x10c, 4, "88888888", "null"),
        row(7, "rsp_writeback", 0x084, 4, "77777777", "null"),
        row(8, "rsp_writeback", 0x18c, 4, "99999999", "null"),
        row(9, "undeclared", 0x18c, 4, "aaaaaaaa", "null"),
        row(10, "pi_dma", 0x040, 4, "00000000", "null"),
    ];
    let last = [
        ("00000000", "11111111", 0),
        ("00000080", "22222222", 1),
        ("00000084", "77777777", 6),
        ("00000100", "55555555", 3),
        ("0000010c", "88888888", 5),
        ("00000180", "33333333", 2),
        ("00000184", "44444444", 2),
        ("00000188", "66666666", 4),
        ("0000018c", "aaaaaaaa", 8),
    ]
    .map(|(at, word, index): (_, _, usize)| {
        format!(r#"{{"at":"{at}","word":"{word}",{}"#, rows[index])
    });
    let first = rows.map(|row| format!("{{{row}"));
    let (_, section) = record.split_once("\"vector_writes\":").expect("armed section");
    assert_eq!(
        section,
        format!(
            r#"{{"cap":16,"total":10,"first":[{}],"last_by_word":[{}]}}}}}}"#,
            first.join(","),
            last.join(",")
        )
    );
}

fn at(exception: CpuException, pc: u32) -> CpuFault {
    CpuFault {
        at: ExecutionKey::new(INSTALL_BANK, GuestPc::new(pc)),
        kind: CpuFaultKind::Exception {
            exception,
            epc: GuestPc::new(pc),
            branch_delay: false,
            instruction_code: 0,
            bad_vaddr: None,
            coprocessor: None,
        },
    }
}

const STORM_ENTRIES: u64 = 100_001;

#[test]
fn normal_exceptions_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    let mut bytes = vec![0u8; RDRAM_BYTES];
    unsafe { crate::register_process_rdram(bytes.as_mut_ptr(), bytes.len()) };
    let mem = Rdram::new(&mut bytes);
    for _ in 0..STORM_ENTRIES + 10 {
        // The same system call from the same state, every time.
        let mut ctx = RsContext::new();
        super::super::enter_guest_exception(at(CpuException::Syscall, 0x8000_3000), &mut ctx, &mem);
    }
    for turn in 0..STORM_ENTRIES + 10 {
        // One refill site walking memory: the registers advance.
        let mut ctx = RsContext::new();
        ctx.set_r(4, turn);
        super::super::enter_guest_exception(
            at(CpuException::TlbRefillLoad, 0x8000_3100),
            &mut ctx,
            &mem,
        );
    }
    println!("\nRECORD {}", fn64_diag::snapshot_json());
}

#[test]
fn storm_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    let mut bytes = vec![0u8; RDRAM_BYTES];
    unsafe { crate::register_process_rdram(bytes.as_mut_ptr(), bytes.len()) };
    let mem = Rdram::new(&mut bytes);
    let mut ctx = RsContext::new();
    let mut entries = 0u64;
    // The general vector itself faults, and its garbage moves a register.
    while fn64_diag::exception::storm().is_none() && entries < 2 * STORM_ENTRIES {
        ctx.set_r(2, entries);
        super::super::enter_guest_exception(
            at(CpuException::AddressErrorLoad, 0x8000_0184),
            &mut ctx,
            &mem,
        );
        entries += 1;
    }
    println!("\nENTRIES {entries}");
    println!("\nRECORD {}", fn64_diag::snapshot_json());
}

#[test]
fn storm_cutoff_trips_on_a_faulting_vector_and_not_on_normal_exceptions() {
    let cutoff = [("FN64_EXC_STORM_CUTOFF", "1")];
    let (normal, _) = child_output("exception_forensics::normal_exceptions_child", &cutoff);
    assert!(
        marked(&normal, "RECORD ")
            .ends_with(r#""exception_forensics":{"storm_limit":100000,"storm":null}}"#),
        "{normal}"
    );

    let (storm, stderr) = child_output("exception_forensics::storm_child", &cutoff);
    // The first entry is not yet nested, so the run starts at the second.
    assert_eq!(marked(&storm, "ENTRIES "), (STORM_ENTRIES + 1).to_string());
    assert!(
        marked(&storm, "RECORD ").ends_with(
            r#""storm":{"tag":"exception_storm","code":"00000004","epc":"80000184","vector":"80000180","nested":true,"consecutive":100001,"thread":null}}}"#
        ),
        "{storm}"
    );
    assert!(stderr.contains("[exception-forensics] exception_storm: "), "{stderr}");

    // Off by default, however long it storms.
    let (off, _) = child_output("exception_forensics::storm_child", &[]);
    assert_eq!(marked(&off, "ENTRIES "), (2 * STORM_ENTRIES).to_string());
    assert!(!marked(&off, "RECORD ").contains("exception_forensics"));
}
