use super::guest_exception::{child_output, CHILD};
use super::*;
use crate::test_support::marked;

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
pub(super) fn execute(words: &[u32], ctx: &mut RsContext, mem: &mut Rdram<'_>) -> BlockRun {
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

    // The upper half and the odd register differ, so a view that mixes them in
    // prints a different value.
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
        .map(|sample| {
            // `every_sample_names_the_operand_source_and_call_context` covers
            // the rest; here it need only follow, once per site.
            let (site, context) = sample.split_once(" field=0 ra=").expect("call context");
            assert!(context.ends_with(" xfer= 1"), "{context}");
            site.strip_suffix(" word.by=unwatched").unwrap_or(site)
        })
        .collect();
    let default_status = RsContext::new().cop0_status;
    let fcsr = FCSR_ENABLE_DIVIDE_BY_ZERO | FCSR_CAUSE_DIVIDE_BY_ZERO;
    let mut expected = [
        format!("code=00000005 exc=AdES epc=80007000 bd=0 exl=0 cp0_epc=80007000 status={default_status:08x} fr=0 fcsr=00000000 badvaddr=ffffffff80000402 word=ac850002 rs=r4:ffffffff80000400 rt=r5:0123456789abcdef"),
        format!("code=00000005 exc=AdES epc=80007004 bd=1 exl=1 cp0_epc=80002000 status={:08x} fr=0 fcsr=00000000 badvaddr=ffffffff80000402 word=ac850002 rs=r4:ffffffff80000400 rt=r5:0123456789abcdef", default_status | STATUS_EXL),
        format!("code=0000000c exc=Ov epc=80007000 bd=0 exl=0 cp0_epc=80007000 status={default_status:08x} fr=0 fcsr=00000000 badvaddr=none word=00a61820 rs=r5:000000007fffffff rt=r6:0000000000000001"),
        format!("code=0000000f exc=FPE epc=80007000 bd=0 exl=0 cp0_epc=80007000 status={STATUS_CU1:08x} fr=0 fcsr={fcsr:08x} badvaddr=none word=460e6103 fs=f12:fgr=12.lo:slot=aaaaaaaa3f800000:s=3f800000(1.0) ft=f14:fgr=14.lo:slot=0000000000000000:s=00000000(0.0)"),
        format!("code=0000000f exc=FPE epc=80007004 bd=0 exl=0 cp0_epc=80007004 status={:08x} fr=1 fcsr={fcsr:08x} badvaddr=none word=462f6943 fs=f13:fgr=13:d=4000000000000000(2.0) ft=f15:fgr=15:d=0000000000000000(0.0)", STATUS_CU1 | STATUS_FR),
        format!("code=00000004 exc=AdEL epc=80001002 bd=0 exl=0 cp0_epc=80001002 status={default_status:08x} fr=0 fcsr=00000000 badvaddr=ffffffff80001002 word=unavailable"),
    ];
    expected.sort();
    assert_eq!(samples, expected);
    assert!(rows.contains(&"exc:0000000b 1"), "CpU still counts: {rows:?}");
    assert!(rows.contains(&"exc.epc:00000005:80007000 2"), "{rows:?}");
}

/// Everything the guest can see after the vector-write scenario.
fn vector_write_scenario() -> (Vec<BlockRun>, String, &'static [u8]) {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let mut rom = vec![0u8; 0x1000];
    rom[..8].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0x11, 0x22, 0x33, 0x44]);
    crate::load_rom(rom);
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(RDRAM_BYTES);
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
        r#"{"seq":1,"guest_exceptions_before":0,"writer":"cpu_store","physical":"00000184","len":4,"first_bytes":"3c1a8003","field":0,"pc":"80007004","thread":null}"#,
        r#"{"seq":2,"guest_exceptions_before":0,"writer":"cpu_store","physical":"00000184","len":4,"first_bytes":"275a1234","field":0,"pc":"80007004","thread":null}"#,
        r#"{"seq":3,"guest_exceptions_before":1,"writer":"pi_dma","physical":"00000180","len":8,"first_bytes":"deadbeef","field":0,"thread":null}"#,
        r#"{"seq":4,"guest_exceptions_before":1,"writer":"rdp_write","physical":"00000100","len":1,"first_bytes":"77","field":0,"thread":null}"#,
        r#"{"seq":5,"guest_exceptions_before":1,"writer":"undeclared","physical":"00000188","len":1,"first_bytes":"99","field":0,"thread":null}"#,
        r#"{"seq":6,"guest_exceptions_before":2,"writer":"cpu_store","physical":"00000082","len":2,"first_bytes":"abcd","field":0,"pc":null,"host_helper":true,"thread":null}"#,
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

const JALR_R31_R9: u32 = 0x0120_f809;
const LW_T3_0_A2: u32 = 0x8ccb_0000;
const LW_T5_8_T3: u32 = 0x8d6d_0008;

/// A call, a store of a bad pointer, then a load through it: the shape of a
/// guest thread that dies on a value something else left in memory.
#[test]
fn bad_pointer_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    fn64_diag::arm();
    with_host(|host| *host = crate::HostState::default());
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(RDRAM_BYTES);
    let (pointer, length) = (bytes.as_mut_ptr(), bytes.len());
    unsafe { crate::register_process_rdram(pointer, length) };
    let mut ctx = RsContext::new();
    ctx.set_r(9, BASE | 0x7100);
    ctx.set_r(29, BASE | 0x6000);
    execute(&[JALR_R31_R9, 0], &mut ctx, &mut Rdram::new(&mut bytes));

    crate::ACTIVE_THREAD_ID.with(|id| id.set(Some(7)));
    super::super::exception_forensics::note_vi_interrupts(2);
    ctx.set_r(4, BASE | 0x100c);
    ctx.set_r(5, 0x8000_0401);
    execute(&[0, SW_R5_4_R4, 0], &mut ctx, &mut Rdram::new(&mut bytes));

    super::super::exception_forensics::note_vi_interrupts(1);
    for index in 4..8 {
        ctx.set_r(index, 0xa000 + index as u64);
    }
    ctx.set_r(6, BASE | 0x1010);
    fault_and_enter(&[LW_T3_0_A2, LW_T5_8_T3], ctx, &mut bytes);
    for entry in fn64_diag::snapshot() {
        println!("\nROW {}", entry.id);
    }
}

#[test]
fn every_sample_names_the_operand_source_and_call_context() {
    const CHILD_TEST: &str = "exception_forensics::bad_pointer_child";
    let sample = |env: &[(&str, &str)]| {
        let (stdout, _) = child_output(CHILD_TEST, env);
        marked(&stdout, "ROW exc.sample:").to_owned()
    };
    let context = [
        " field=3 ra=ffffffff80007008 sp=ffffffff80006000 a0=000000000000a004",
        " a1=000000000000a005 a2=ffffffff80001010 a3=000000000000a007",
        " gpr=00000000,00000000,00000000,00000000,0000a004,0000a005,80001010,0000a007",
        ",00000000,80007100,00000000,80000401",
        &",00000000".repeat(17),
        ",80006000,00000000,80007008",
        " code=80006fc4:",
        &"00000000,".repeat(15),
        "8ccb0000,8d6d0008",
        &",00000000".repeat(7),
        " caller=80006fc8:",
        &"00000000,".repeat(14),
        "8ccb0000,8d6d0008,00000000,00000000",
        " xfer=80007000>80007100/80007008",
    ]
    .concat();
    // `execute` installs the program itself through the host accessors.
    let store = "cpu_store@80007004/field=2/thread=7";
    let held = format!(" rs.at=00001010:{store}");
    for (env, last, held, word_by) in [
        (&[][..], "unwatched", "", "unwatched"),
        (&[("FN64_EXC_RAM_WATCH", "0x1000..0x1200")], store, &held, "unwatched"),
        (
            &[("FN64_EXC_RAM_WATCH", "0x0..0x10000")],
            store,
            &held,
            "cpu_store@host/field=3/thread=7",
        ),
        (&[("FN64_EXC_RAM_WATCH", "1100..1200")], "unwatched", "", "unwatched"),
    ] {
        let sample = sample(env);
        let expected = format!(
            " word=8d6d0008 rs=r11:ffffffff80000401 rs.def=80007000:8ccb0000 rs.mem=00001010:80000401:{last}{held} word.by={word_by}{context}"
        );
        assert!(sample.ends_with(&expected), "{sample}\nexpected {expected}");
    }
}

/// Writes into and around 0x1000..0x1200 through the CPU, both CPU-started
/// DMA engines and an undeclared store, with VI interrupts in between.
fn ram_write_scenario() -> (Vec<BlockRun>, String, &'static [u8]) {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let mut rom = vec![0u8; 0x1000];
    rom[..8].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0x11, 0x22, 0x33, 0x44]);
    crate::load_rom(rom);
    // The retrace presents, so this one needs a full memory and a renderer.
    let mut bytes = crate::test_support::process_lifetime_rdram();
    let (pointer, length) = (bytes.as_mut_ptr(), bytes.len());
    unsafe { crate::register_process_rdram(pointer, length) };
    crate::set_render_backend(Box::new(crate::test_support::CompleteRenderBackend), length);
    let mmio = |address: u64, value: u32| {
        assert!(crate::pi::write_raw_mmio_word(BASE | address, value));
    };
    let settle = |engine: &str| {
        crate::advance_virtual_time(crate::next_device_deadline().expect(engine));
    };

    let mut runs = Vec::new();
    let mut ctx = RsContext::new();
    ctx.set_r(5, 0x0102_0304);
    for (words, base) in [
        (&[0, SW_R5_4_R4, 0][..], 0x100c),
        (&[BEQ_R0_R0_2, SW_R5_4_R4, 0][..], 0x11f8),
        // The words on either side of the range.
        (&[SW_R5_4_R4][..], 0x0ff8),
        (&[SW_R5_4_R4][..], 0x11fc),
    ] {
        ctx.set_r(4, BASE | base);
        runs.push(execute(words, &mut ctx, &mut Rdram::new(&mut bytes)));
    }

    // PI: cartridge to 0x1080.
    mmio(0x2460_0000, 0x1080);
    mmio(0x2460_0004, 0x1000_0000);
    mmio(0x2460_000c, 7);
    settle("raw PI DMA deadline");

    // SP: DMEM to 0x1040, started by the CPU.
    mmio(0x2400_0000, 0x5a5a_0001);
    mmio(0x2400_0004, 0x5a5a_0002);
    mmio(0x2404_0000, 0);
    mmio(0x2404_0004, 0x1040);
    mmio(0x2404_000c, 7);
    settle("raw SP DMA deadline");

    poke_words(&mut bytes, &[(0x10c0, 0xcccc_cccc)]);
    // The change above is found at the next VI interrupt and belongs to the
    // field that interrupt ends; the store below belongs to the next one.
    mmio(0x2440_000c, 2);
    mmio(0x2440_0018, 525);
    const FIELD_CYCLES: u64 = 1_000;
    crate::vi::arm_vi_retrace(FIELD_CYCLES);
    crate::advance_virtual_time(crate::sim_time() + FIELD_CYCLES / 2);
    ctx.set_r(4, BASE | 0x10fc);
    runs.push(execute(&[SW_R5_4_R4], &mut ctx, &mut Rdram::new(&mut bytes)));
    (runs, format!("{:?}", ctx.evidence_snapshot_v1()), bytes)
}

#[test]
fn ram_writes_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    let (runs, context, bytes) = ram_write_scenario();
    let digest = sha2::Sha256::digest(&bytes);
    println!(
        "\nGUEST {runs:?} {context} {digest:x?} time={} epoch={:?} devices={:?}",
        crate::sim_time(),
        fn64_cpu_runtime::guest_write_epoch(),
        with_host(|host| host.device_fabric.snapshot()),
    );
    println!("\nRECORD {}", fn64_diag::snapshot_json());
}

#[test]
fn ram_watch_names_each_writer_and_field_and_changes_nothing_the_guest_sees() {
    const CHILD_TEST: &str = "exception_forensics::ram_writes_child";
    let (off, _) = child_output(CHILD_TEST, &[]);
    assert!(!marked(&off, "RECORD ").contains("exception_forensics"));
    let row = |seq: u32, writer: &str, at: u32, len: u32, first: &str, rest: &str| {
        format!(
            r#""seq":{seq},"guest_exceptions_before":0,"writer":"{writer}","physical":"{at:08x}","len":{len},"first_bytes":"{first}","field":{rest},"thread":null}}"#
        )
    };
    let rows = [
        row(1, "cpu_store", 0x1010, 4, "01020304", r#"0,"pc":"80007004""#),
        row(2, "cpu_store", 0x11fc, 4, "01020304", r#"0,"pc":"80007004""#),
        row(3, "pi_dma", 0x1080, 8, "deadbeef", "0"),
        row(4, "sp_dma", 0x1040, 8, "5a5a0001", "0"),
        row(5, "undeclared", 0x10c0, 4, "cccccccc", "0"),
        row(6, "cpu_store", 0x1100, 4, "01020304", r#"1,"pc":"80007000""#),
    ];
    let last = [
        ("00001010", "01020304", 0),
        ("00001040", "5a5a0001", 3),
        ("00001044", "5a5a0002", 3),
        ("00001080", "deadbeef", 2),
        ("00001084", "11223344", 2),
        ("000010c0", "cccccccc", 4),
        ("00001100", "01020304", 5),
        ("000011fc", "01020304", 1),
    ]
    .map(|(at, word, index): (_, _, usize)| {
        format!(r#"{{"at":"{at}","word":"{word}",{}"#, rows[index])
    });
    let first = rows.map(|row| format!("{{{row}"));
    let writes = format!(
        r#""ram_writes":{{"ranges":[["00001000","00001200"]],"cap":256,"total":6,"first":[{}],"last_by_word":[{}]}}"#,
        first.join(","),
        last.join(",")
    );
    let watch = ("FN64_EXC_RAM_WATCH", "0x1000..0x1200");
    let (ram, _) = child_output(CHILD_TEST, &[watch]);
    let (both, _) = child_output(CHILD_TEST, &[watch, ("FN64_EXC_VECTOR_WATCH", "1")]);
    let vectors = r#""vector_writes":{"cap":16,"total":0,"first":[],"last_by_word":[]},"#;
    for (on, before) in [(&ram, ""), (&both, vectors)] {
        assert_eq!(marked(&off, "GUEST "), marked(on, "GUEST "));
        let (_, section) = marked(on, "RECORD ")
            .split_once("\"exception_forensics\":")
            .expect("armed section");
        assert_eq!(section, format!("{{{before}{writes}}}}}"));
    }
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
    unsafe { super::super::exception_forensics::arm_write_watch(pointer, length, Some(16), &[]) };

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
        &bytes,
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
            unsafe { super::super::exception_forensics::arm_write_watch(pointer, length, Some(16), &[]) };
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
            r#""seq":{seq},"guest_exceptions_before":0,"writer":"{writer}","physical":"{at:08x}","len":{len},"first_bytes":"{first}","field":0,"thread":{thread}}}"#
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

/// Runs `words` to a fault after `case * 8` no-ops, so each case is a
/// site of its own, and prints the sample it left.
fn sample_case(case: usize, words: &[u32], ctx: RsContext, bytes: &mut [u8]) {
    let mut program = vec![0u32; 8 * (case + 1)];
    program.extend_from_slice(words);
    fault_and_enter(&program, ctx, bytes);
}

/// The PC of `words[index]` in [`sample_case`]`(case, words)`.
fn case_pc(case: usize, index: usize) -> u32 {
    INSTALL_PC.get() + 4 * (8 * (case + 1) + index) as u32
}

const LUI_RA_8000: u32 = 0x3c1f_8000;
const JAL_80007000: u32 = 0x0c00_1c00;
const LW_T0_2_RA: u32 = 0x8fe8_0002;
const LW_T0_0_RA: u32 = 0x8fe8_0000;
const LW_T1_0_T0: u32 = 0x8d09_0000;
const LBU_T0_1_A0: u32 = 0x9088_0001;
const LBU_T0_2_A0: u32 = 0x9088_0002;
const LBU_T0_3_A0: u32 = 0x9088_0003;
const LH_T0_2_A0: u32 = 0x8488_0002;
const LWC1_F12_0_A0: u32 = 0xc48c_0000;
const LWC1_F13_4_A0: u32 = 0xc48d_0004;
const LWC1_F12_16_A0: u32 = 0xc48c_0010;
const LWC1_F13_20_A0: u32 = 0xc48d_0014;
const SWC1_F13_0_A1: u32 = 0xe4ad_0000;
const MOV_S_F13_F14: u32 = 0x4600_7346;
const DIV_S_F4_F12_F13: u32 = 0x460d_6103;
const LDC1_F12_8_A0: u32 = 0xd48c_0008;
const DIV_S_F4_F13_F14: u32 = 0x460e_6903;
const DIV_D_F4_F12_F14: u32 = 0x462e_6103;
const STATUS_KX: u32 = 1 << 7;
const STATUS_UX: u32 = 1 << 5;
const STATUS_KSU_USER: u32 = 0b10 << 3;

/// A valid global mapping of the 8 KiB at `virtual_pair` to two pages.
fn map_pair(ctx: &mut RsContext, index: usize, virtual_pair: u64, physical: [u32; 2]) {
    const VALID_GLOBAL: u32 = 0b011;
    ctx.tlb_entries.write(
        index,
        fn64_cpu_runtime::TlbEntryRaw {
            page_mask: 0,
            entry_hi: virtual_pair,
            entry_lo0: (physical[0] >> 12) << 6 | VALID_GLOBAL,
            entry_lo1: (physical[1] >> 12) << 6 | VALID_GLOBAL,
        },
    );
}

#[test]
fn operand_sources_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    fn64_diag::arm();
    let mut bytes = vec![0u8; RDRAM_BYTES];
    poke_words(
        &mut bytes,
        &[
            (0x1000, 0x8000_0401),
            (0x1004, 0x3ff0_0000),
            (0x1008, 0x4000_0000),
            (0x100c, 0x3f80_0000),
            (0x1010, 0x3fc0_0000),
            (0x1014, 0x4040_0000),
            (0x1020, 0x0001_0503),
            (0x3000, 0x8000_0401),
        ],
    );

    let mut linked = RsContext::new();
    linked.set_r(31, BASE | 0x1000);
    // The call wrote $ra, not the LUI before it.
    sample_case(0, &[LUI_RA_8000, JAL_80007000, LW_T0_2_RA], linked.clone(), &mut bytes);
    // The call also replaced the base the pointer was loaded through.
    sample_case(1, &[LW_T0_0_RA, JAL_80007000, LW_T1_0_T0], linked, &mut bytes);

    let mut fpu = fpu_context(false, &[]);
    fpu.set_r(4, BASE | 0x1000);
    // An odd `fs` names the even register, whose low half is the doubleword's
    // last word.
    sample_case(2, &[LWC1_F13_4_A0, LDC1_F12_8_A0, DIV_S_F4_F13_F14], fpu.clone(), &mut bytes);
    // Two loads made the pair, so naming one of them is not enough.
    sample_case(3, &[LWC1_F12_0_A0, LWC1_F13_4_A0, DIV_D_F4_F12_F14], fpu, &mut bytes);

    // With KX this address is mapped, and only its sign extension is KSEG0.
    let mut wide = RsContext::new();
    wide.cop0_status |= STATUS_KX;
    wide.set_r(6, 0x0000_0000_8000_1000);
    map_pair(&mut wide, 0, 0x0000_0000_8000_0000, [0x2000, 0x3000]);
    sample_case(4, &[LW_T3_0_A2, LW_T5_8_T3], wide, &mut bytes);

    // User mode with UX: by the time of the sample the CPU is in kernel mode
    // without KX, where the same address is KSEG0.
    const USER_PC: GuestPc = GuestPc::new(0x0040_0000);
    let mut user = RsContext::new();
    user.cop0_status = STATUS_KSU_USER | STATUS_UX;
    user.set_r(6, 0x0000_0000_8000_1000);
    map_pair(&mut user, 0, 0x0000_0000_8000_0000, [0x2000, 0x3000]);
    map_pair(&mut user, 1, u64::from(USER_PC.get()), [0x5000, 0x6000]);
    let words = [0, 0, LW_T3_0_A2, LW_T5_8_T3];
    let mut mem = Rdram::new(&mut bytes);
    for (index, &word) in words.iter().enumerate() {
        mem.store_w(BASE | (0x5000 + 4 * index as u64), word);
    }
    let mut catalog = CodeCatalog::new();
    catalog
        .register(CodeBank::new(INSTALL_BANK, USER_PC, words.to_vec()).unwrap())
        .unwrap();
    let run = run_bank(
        &catalog,
        INSTALL_BANK,
        ExecutionKey::new(INSTALL_BANK, USER_PC),
        InstructionBudget::new(8).unwrap(),
        &mut user,
        &mut mem,
    )
    .unwrap();
    let BlockExit::Fault(fault) = run.exit else {
        panic!("expected a fault, got {:?}", run.exit);
    };
    super::super::enter_guest_exception(fault, &mut user, &mem);

    // Loads that start off a word boundary.
    for (index, load) in [LBU_T0_1_A0, LBU_T0_2_A0, LBU_T0_3_A0, LH_T0_2_A0].into_iter().enumerate() {
        let mut ctx = RsContext::new();
        ctx.set_r(4, BASE | 0x1020);
        sample_case(5 + index, &[load, LW_T1_0_T0], ctx, &mut bytes);
    }

    // Two different singles through the even and the odd transfer view of one
    // register. Arithmetic reads the odd operand somewhere else.
    let loads = [LWC1_F12_16_A0, LWC1_F13_20_A0];
    let mut fpu = fpu_context(false, &[]);
    fpu.set_r(4, BASE | 0x1000);
    sample_case(9, &[loads[0], loads[1], DIV_S_F4_F13_F14], fpu.clone(), &mut bytes);
    sample_case(10, &[loads[0], loads[1], DIV_S_F4_F12_F13], fpu.clone(), &mut bytes);
    // An odd arithmetic result is not the upper half of the even double.
    sample_case(11, &[loads[0], loads[1], MOV_S_F13_F14, DIV_D_F4_F12_F14], fpu.clone(), &mut bytes);
    // A store takes the odd half. Nothing maps this address.
    fpu.set_r(5, 0x0040_0000);
    sample_case(12, &[loads[0], loads[1], SWC1_F13_0_A1], fpu, &mut bytes);

    for entry in fn64_diag::snapshot() {
        println!("\nROW {}", entry.id);
    }
}

/// The operands and their sources in the sample at `epc`, which sit between
/// its word and its call context.
fn sampled_sources(stdout: &str, epc: u32) -> &str {
    let epc = format!(" epc={epc:08x} ");
    let sample = stdout
        .lines()
        .find(|line| line.contains("ROW exc.sample:") && line.contains(&epc))
        .unwrap_or_else(|| panic!("no{epc}in {stdout}"));
    let (_, sources) = sample.split_once(" word=").expect("word");
    sources.split_once(" word.by=").expect("word.by").0
}

#[test]
fn an_operand_source_is_the_instruction_and_memory_that_really_supplied_it() {
    let (stdout, _) = child_output("exception_forensics::operand_sources_child", &[]);
    let sample = |epc| sampled_sources(&stdout, epc);
    let pc = case_pc;
    let mut wrong = Vec::new();
    for (epc, expected) in [
        (pc(0, 1), format!(" rs.def={:08x}:0c001c00", pc(0, 1))),
        (pc(1, 1), format!(" rs.def={:08x}:8fe80000", pc(1, 0))),
        (
            pc(2, 2),
            format!(" fs.def={:08x}:d48c0008 fs.mem=0000100c:3f800000:unwatched", pc(2, 1)),
        ),
        (
            pc(3, 2),
            format!(
                " fs.lo.def={:08x}:c48c0000 fs.lo.mem=00001000:80000401:unwatched fs.hi.def={:08x}:c48d0004 fs.hi.mem=00001004:3ff00000:unwatched",
                pc(3, 0),
                pc(3, 1)
            ),
        ),
        (
            pc(4, 1),
            format!(" rs.def={:08x}:8ccb0000 rs.mem=00003000:80000401:unwatched", pc(4, 0)),
        ),
        (
            0x0040_000c,
            " rs.def=00400008:8ccb0000 rs.mem=00003000:80000401:unwatched".to_owned(),
        ),
        (pc(5, 1), format!(" rs.def={:08x}:90880001 rs.mem=00001020:00010503:unwatched", pc(5, 0))),
        (pc(6, 1), format!(" rs.def={:08x}:90880002 rs.mem=00001020:00010503:unwatched", pc(6, 0))),
        (pc(7, 1), format!(" rs.def={:08x}:90880003 rs.mem=00001020:00010503:unwatched", pc(7, 0))),
        (pc(8, 1), format!(" rs.def={:08x}:84880002 rs.mem=00001020:00010503:unwatched", pc(8, 0))),
        (
            pc(9, 2),
            format!(" fs.def={:08x}:c48c0010 fs.mem=00001010:3fc00000:unwatched", pc(9, 0)),
        ),
        (
            pc(10, 2),
            format!(" fs.def={:08x}:c48c0010 fs.mem=00001010:3fc00000:unwatched", pc(10, 0)),
        ),
        (
            pc(11, 3),
            format!(
                " fs.lo.def={:08x}:c48c0010 fs.lo.mem=00001010:3fc00000:unwatched fs.hi.def={:08x}:c48d0014 fs.hi.mem=00001014:40400000:unwatched",
                pc(11, 0),
                pc(11, 1)
            ),
        ),
        (
            pc(12, 2),
            format!(" ft.def={:08x}:c48d0014 ft.mem=00001014:40400000:unwatched", pc(12, 1)),
        ),
    ] {
        let sources = sample(epc);
        let at = sources.find(".def=").map_or(sources.len(), |def| {
            sources[..def].rfind(' ').expect("a name before .def")
        });
        if sources[at..] != expected {
            wrong.push(format!("{epc:08x}: {}\n expected {expected}", &sources[at..]));
        }
    }
    for (epc, value) in [
        (pc(9, 2), " fs=f13:fgr=12.lo:slot=404000003fc00000:s=3fc00000(1.5) ft=f14:fgr=14.lo:slot=0000000000000000:s=00000000(0.0)"),
        (pc(10, 2), " fs=f12:fgr=12.lo:slot=404000003fc00000:s=3fc00000(1.5) ft=f13:fgr=13.lo:slot=0000000000000000:s=00000000(0.0)"),
        (pc(11, 3), " fs=f12:fgr=12:d=404000003fc00000(32.0"),
        (pc(12, 2), " ft=f13:fgr=12.hi:slot=404000003fc00000:s=40400000(3.0)"),
    ] {
        let sources = sample(epc);
        if !sources.contains(value) {
            wrong.push(format!("{epc:08x}: {sources}\n expected {value}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `(load f12, move f12 from f2, divide f12 by f14)`, the move on `$zero` or
/// on a clear FP condition, and whether that moves.
const CONDITIONAL_MOVES: [(u32, u32, u32, bool); 8] = [
    (LWC1_F12_16_A0, 0x4600_1311, DIV_S_F4_F12_F14, true), // MOVF.S
    (LWC1_F12_16_A0, 0x4601_1311, DIV_S_F4_F12_F14, false), // MOVT.S
    (LWC1_F12_16_A0, 0x4600_1312, DIV_S_F4_F12_F14, true), // MOVZ.S
    (LWC1_F12_16_A0, 0x4600_1313, DIV_S_F4_F12_F14, false), // MOVN.S
    (LDC1_F12_16_A0, 0x4620_1311, DIV_D_F4_F12_F14, true), // MOVF.D
    (LDC1_F12_16_A0, 0x4621_1311, DIV_D_F4_F12_F14, false), // MOVT.D
    (LDC1_F12_16_A0, 0x4620_1312, DIV_D_F4_F12_F14, true), // MOVZ.D
    (LDC1_F12_16_A0, 0x4620_1313, DIV_D_F4_F12_F14, false), // MOVN.D
];
const LDC1_F12_16_A0: u32 = 0xd48c_0010;
const CONDITIONAL_MOVE_FR: &str = "EXCEPTION_FORENSICS_TEST_FR";

#[test]
fn conditional_moves_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    fn64_diag::arm();
    let mut bytes = vec![0u8; RDRAM_BYTES];
    poke_words(&mut bytes, &[(0x1010, 0x3fc0_0000), (0x1014, 0x4040_0000)]);
    let fr = crate::diag_env::diag_env_present(CONDITIONAL_MOVE_FR);
    for (case, (load, conditional, divide, _)) in CONDITIONAL_MOVES.into_iter().enumerate() {
        let mut fpu = fpu_context(fr, &[(2, 0x4000_0000_4000_0000)]);
        fpu.set_r(4, BASE | 0x1000);
        sample_case(case, &[load, conditional, divide], fpu, &mut bytes);
    }
    for entry in fn64_diag::snapshot() {
        println!("\nROW {}", entry.id);
    }
}

/// Which of the two instructions supplied `f12` shows in its value and not in
/// the words, so neither is named.
#[test]
fn an_operand_a_conditional_move_may_have_written_has_no_named_source() {
    let mut wrong = Vec::new();
    for env in [&[][..], &[(CONDITIONAL_MOVE_FR, "1")]] {
        let (stdout, _) = child_output("exception_forensics::conditional_moves_child", env);
        for (case, (_, word, _, moves)) in CONDITIONAL_MOVES.into_iter().enumerate() {
            let value = match (word >> 21 & 1 == 1, moves) {
                (false, true) => ":s=40000000(2.0)",
                (false, false) => ":s=3fc00000(1.5)",
                (true, true) => ":d=4000000040000000(",
                (true, false) => ":d=3fc0000040400000(",
            };
            let sources = sampled_sources(&stdout, case_pc(case, 2));
            if !sources.contains(value) || sources.contains(".def=") || sources.contains(".mem=") {
                wrong.push(format!("{word:08x} {env:?}: {sources}\n expected {value} and no source"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The integer conditional moves came after MIPS III. They write nothing here,
/// so the search for a source need not know them.
#[test]
fn an_integer_conditional_move_is_a_reserved_instruction() {
    const RESERVED_INSTRUCTION: u32 = 10;
    // MOVZ and MOVN a1,a2 on `$zero` and on a2, MOVF and MOVT a1,a2.
    for word in [0x00c0_280a, 0x00c6_280a, 0x00c0_280b, 0x00c6_280b, 0x00c0_2801, 0x00c1_2801] {
        let mut bytes = vec![0u8; RDRAM_BYTES];
        let mut ctx = RsContext::new();
        ctx.set_r(5, 1);
        ctx.set_r(6, 2);
        let run = execute(&[word], &mut ctx, &mut Rdram::new(&mut bytes));
        let BlockExit::Fault(fault) = run.exit else {
            panic!("{word:08x}: expected a fault, got {:?}", run.exit);
        };
        fault.enter_exception(&mut ctx);
        assert_eq!((ctx.cop0_cause >> 2 & 31, ctx.r(5)), (RESERVED_INSTRUCTION, 1), "{word:08x}");
    }
}

#[test]
fn split_ranges_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    with_host(|host| *host = crate::HostState::default());
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(RDRAM_BYTES);
    let (pointer, length) = (bytes.as_mut_ptr(), bytes.len());
    unsafe { crate::register_process_rdram(pointer, length) };
    let words: Vec<(u32, u32)> = (0x1000..0x1040).step_by(4).map(|at| (at, 0x0101_0101 + at)).collect();
    poke_words(&mut bytes, &words);
    fn64_cpu_runtime::notify_pi_dma_write(0x1000, 0x40);
    // One undeclared change across two ranges that touch.
    poke_words(&mut bytes, &[(0x102c, 0xffff_ffff), (0x1030, 0xffff_ffff)]);
    super::super::exception_forensics::note_vi_interrupts(1);
    println!("\nRECORD {}", fn64_diag::snapshot_json());
}

#[test]
fn one_write_across_several_ranges_is_one_event_and_the_last_writer_of_each() {
    let (stdout, _) = child_output(
        "exception_forensics::split_ranges_child",
        &[("FN64_EXC_RAM_WATCH", "1000..1008,1010..1018,1020..1030,1030..1038")],
    );
    let record = marked(&stdout, "RECORD ");
    let event = |seq: u32, writer: &str, at: u32, len: u32, first: &str| {
        format!(
            r#""seq":{seq},"guest_exceptions_before":0,"writer":"{writer}","physical":"{at:08x}","len":{len},"first_bytes":"{first}","field":0,"thread":null}}"#
        )
    };
    let dma = event(1, "pi_dma", 0x1000, 0x40, "01011101");
    let undeclared = event(2, "undeclared", 0x102c, 8, "ffffffff");
    assert!(
        record.contains(&format!(r#""total":2,"first":[{{{dma},{{{undeclared}],"#)),
        "{record}"
    );
    let last: Vec<String> = (0x1000u32..0x1038)
        .step_by(4)
        .filter(|at| !matches!(at, 0x1008..0x1010 | 0x1018..0x1020))
        .map(|at| match at {
            0x102c | 0x1030 => format!(r#"{{"at":"{at:08x}","word":"ffffffff",{undeclared}"#),
            _ => format!(r#"{{"at":"{at:08x}","word":"{:08x}",{dma}"#, 0x0101_0101 + at),
        })
        .collect();
    assert!(
        record.contains(&format!(r#""last_by_word":[{}]"#, last.join(","))),
        "{record}"
    );
}

/// While a renderer or RSP commit holds RDRAM as `&mut [u8]`, reading it
/// through the registered pointer is an aliasing violation.
#[test]
fn commit_borrows_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    use super::super::exception_forensics::registered_reads;
    let live = install_vector_bank();
    let mut bytes = vec![0u8; RDRAM_BYTES];
    let (pointer, length) = (bytes.as_mut_ptr(), bytes.len());
    unsafe {
        super::super::exception_forensics::arm_write_watch(
            pointer,
            length,
            Some(16),
            &[(0x1000, 0x1100)],
        )
    };
    // Seals the journal, which the tracked commits below append to.
    crate::ACTIVE_THREAD_ID.with(|id| id.set(Some(9)));
    let entry = GuestPc::new(0x8000_0000);
    let (transaction, _) = live.begin_host_abi_transaction(
        entry,
        ExecutionKey::new(INSTALL_BANK, entry),
        &Rdram::new(&mut bytes),
    );
    live.finish_host_abi_transaction(transaction, &Rdram::new(&mut bytes));
    let armed = registered_reads();
    super::super::track_rdp_renderer_mutation(&mut bytes, |bytes| {
        // An executable range, a watched one outside it, and a writer that
        // announces itself while the borrow is still in use.
        poke_words(bytes, &[(0x100, 0x1111_1111), (0x1000, 0x2222_2222)]);
        fn64_cpu_runtime::notify_rdp_renderer_write(0x1000, 4);
        poke_words(bytes, &[(0x1010, 0x3333_3333)]);
    });
    let _ = super::super::track_rsp_execution_or_hle_mutation(&mut bytes, |bytes| {
        poke_words(bytes, &[(0x180, 0x4444_4444), (0x1020, 0x5555_5555)]);
    });
    crate::task_dispatch::attribute_renderer_write(&mut bytes, |bytes| {
        poke_words(bytes, &[(0x1030, 0x6666_6666)]);
    });
    println!("\nCOMMITS {}", registered_reads() - armed);
    // The probe does count a read outside a commit.
    fn64_cpu_runtime::notify_pi_dma_write(0x1040, 4);
    assert_ne!(registered_reads(), armed);
    println!("\nRECORD {}", fn64_diag::snapshot_json());
}

#[test]
fn a_commit_is_compared_through_the_borrow_it_writes_through() {
    let (stdout, _) = child_output("exception_forensics::commit_borrows_child", &[]);
    assert_eq!(marked(&stdout, "COMMITS "), "0");
    let record = marked(&stdout, "RECORD ");
    for (writer, at, first) in [
        ("rdp_write", 0x100, "11111111"),
        ("rdp_write", 0x1000, "22222222"),
        ("rdp_write", 0x1010, "33333333"),
        ("rsp_writeback", 0x180, "44444444"),
        ("rsp_writeback", 0x1020, "55555555"),
        ("rdp_write", 0x1030, "66666666"),
    ] {
        let event = format!(
            r#""writer":"{writer}","physical":"{at:08x}","len":4,"first_bytes":"{first}""#
        );
        // Once in `first`, once in `last_by_word`.
        assert_eq!(record.matches(&event).count(), 2, "{event} in {record}");
    }
    assert!(!record.contains("undeclared"), "{record}");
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
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(RDRAM_BYTES);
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
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(RDRAM_BYTES);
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
