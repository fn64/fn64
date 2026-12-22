use super::*;
use fn64_cpu_runtime::{BankId, CpuFault};
use std::process::Command;

pub(super) const CHILD: &str = "FN64_GUEST_EXCEPTION_CENSUS_CHILD";
const STATUS_EXL: u32 = 1 << 1;

fn unaligned_fetch(pc: u32) -> CpuFault {
    CpuFault::instruction_address_error(ExecutionKey::new(BankId::new(1), GuestPc::new(pc)))
}

fn exception_at(exception: CpuException, pc: u32, bad_vaddr: Option<u64>) -> CpuFault {
    fault_at(exception, pc, pc, bad_vaddr)
}

/// `epc` differs from `pc` for a delay-slot fault: it names the branch.
fn fault_at(exception: CpuException, pc: u32, epc: u32, bad_vaddr: Option<u64>) -> CpuFault {
    let at = ExecutionKey::new(BankId::new(1), GuestPc::new(pc));
    CpuFault {
        at,
        kind: CpuFaultKind::Exception {
            exception,
            epc: GuestPc::new(epc),
            branch_delay: epc != pc,
            instruction_code: 0,
            bad_vaddr,
            coprocessor: None,
        },
    }
}

/// Enters `fault` plainly and through the census wrapper from the same
/// starting state; the CP0 state and vector must match. Returns that state.
fn enter_both(fault: CpuFault, start: impl Fn() -> RsContext) -> RsContext {
    let mut plain = start();
    let mut counted = start();
    let plain_vector = fault.enter_exception(&mut plain);
    let counted_vector = super::super::enter_guest_exception(fault, &mut counted, &Rdram::new(&mut []));
    assert_eq!(plain_vector, counted_vector);
    assert_eq!(
        (
            plain.cop0_epc,
            plain.cop0_cause,
            plain.cop0_status,
            plain.cop0_badvaddr
        ),
        (
            counted.cop0_epc,
            counted.cop0_cause,
            counted.cop0_status,
            counted.cop0_badvaddr
        ),
        "counting must not change the exception state it enters"
    );
    counted
}

fn print_census() {
    for entry in fn64_diag::snapshot() {
        println!("\nCENSUS {:?} {} {}", entry.kind, entry.id, entry.count);
    }
}

/// Runs `child` (a test path under `recompiled::tests`) in its own process,
/// because the census and its switches are process-global, and returns its
/// stdout and stderr.
pub(super) fn child_output(child: &str, env: &[(&str, &str)]) -> (String, String) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("recompiled::tests::{child}"),
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    (String::from_utf8(output.stdout).unwrap(), stderr)
}

/// Returns `child`'s census rows but the operand samples, sorted. Rows are
/// found by marker, not line start, because libtest can print
/// `test <name> ... ` on the same line first.
fn child_census(child: &str) -> Vec<String> {
    let (stdout, _) = child_output(&format!("guest_exception::{child}"), &[]);
    let mut census: Vec<String> = stdout
        .lines()
        .filter_map(|l| l.split_once("CENSUS ").map(|(_, row)| row.to_owned()))
        .filter(|row| !row.contains(" exc.sample:"))
        .collect();
    census.sort();
    census
}

fn sorted_rows(rows: Vec<String>) -> Vec<String> {
    let mut rows: Vec<String> = rows
        .into_iter()
        .map(|e| format!("GuestException {e}"))
        .collect();
    rows.sort();
    rows
}

/// Child half of `guest_exception_census_counts_codes_and_caps_epcs`.
#[test]
fn guest_exception_census_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    fn64_diag::arm();
    for i in 0..10u32 {
        if i == 5 {
            crate::ACTIVE_THREAD_ID.with(|cell| cell.set(Some(3)));
        }
        enter_both(unaligned_fetch(0x8000_1002 + 4 * i), RsContext::new);
    }
    // After the cap: an admitted EPC keeps counting and keeps its first
    // sample; an overflow EPC still goes to epc_other.
    enter_both(
        exception_at(
            CpuException::AddressErrorLoad,
            0x8000_1002,
            Some(0xdead_0000),
        ),
        RsContext::new,
    );
    enter_both(unaligned_fetch(0x8000_1002 + 4 * 9), RsContext::new);
    for _ in 0..2 {
        enter_both(
            exception_at(CpuException::TlbRefillLoad, 0x8003_cfdc, Some(0x7519_d4d4)),
            RsContext::new,
        );
    }
    enter_both(
        exception_at(CpuException::IntegerOverflow, 0x8004_324c, None),
        RsContext::new,
    );
    let nested = enter_both(
        exception_at(CpuException::Syscall, 0x8000_3000, None),
        || {
            let mut ctx = RsContext::new();
            ctx.cop0_status |= STATUS_EXL;
            ctx.cop0_epc = 0x8000_2000;
            ctx
        },
    );
    assert_eq!(
        nested.cop0_epc, 0x8000_2000,
        "EXL set: CP0 EPC keeps the outer EPC"
    );
    let delay_slot = enter_both(
        fault_at(CpuException::Breakpoint, 0x8000_4004, 0x8000_4000, None),
        RsContext::new,
    );
    assert_eq!(
        delay_slot.cop0_epc, 0x8000_4000,
        "delay-slot fault: EPC names the branch"
    );
    let host_defect = CpuFault {
        at: ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2000)),
        kind: CpuFaultKind::UnknownBank,
    };
    assert_eq!(
        super::super::enter_guest_exception(host_defect, &mut RsContext::new(), &Rdram::new(&mut [])),
        None
    );
    print_census();
}

#[test]
fn guest_exception_census_counts_codes_and_caps_epcs() {
    let adel = |i: u32| 0x8000_1002 + 4 * i;
    let mut expected = vec![
        "exc:00000002 2".to_owned(),
        "exc:00000004 12".to_owned(),
        "exc:00000008 1".to_owned(),
        "exc:00000009 1".to_owned(),
        "exc:0000000c 1".to_owned(),
        "exc.epc:00000002:8003cfdc 2".to_owned(),
        "exc.epc:00000008:80003000 1".to_owned(),
        "exc.epc:00000009:80004000 1".to_owned(),
        "exc.epc:0000000c:8004324c 1".to_owned(),
        "exc.epc_other:00000004 3".to_owned(),
        "exc.first:00000002:8003cfdc:00000003:7519d4d4 1".to_owned(),
        "exc.first:00000008:80003000:00000003 1".to_owned(),
        "exc.first:00000009:80004000:00000003 1".to_owned(),
        "exc.first:0000000c:8004324c:00000003 1".to_owned(),
    ];
    for i in 0..fn64_diag::MAX_EXCEPTION_EPCS as u32 {
        let hits = if i == 0 { 2 } else { 1 };
        expected.push(format!("exc.epc:00000004:{:08x} {hits}", adel(i)));
        // BadVAddr is the sign-extended 64-bit fetch address (#404).
        let bad = adel(i) as i32 as i64 as u64;
        expected.push(if i < 5 {
            format!("exc.first.host:00000004:{:08x}:{bad:016x} 1", adel(i))
        } else {
            format!("exc.first:00000004:{:08x}:00000003:{bad:016x} 1", adel(i))
        });
    }
    assert_eq!(
        child_census("guest_exception_census_child"),
        sorted_rows(expected),
        "a non-architectural fault must count nothing"
    );
}

/// Child half of `guest_exception_census_counts_a_parked_break_through_the_runner`.
#[test]
fn guest_exception_census_break_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    fn64_diag::arm();
    super::exceptions_fabric::canonical_publication_static_break_replaces_exact_with_parked_fault();
    print_census();
}

#[test]
fn guest_exception_census_counts_a_parked_break_through_the_runner() {
    let epc = BRK_ENTRY.get();
    assert_eq!(
        child_census("guest_exception_census_break_child"),
        sorted_rows(vec![
            "exc:00000009 1".to_owned(),
            format!("exc.epc:00000009:{epc:08x} 1"),
            format!("exc.first:00000009:{epc:08x}:0000b4eb 1"),
        ]),
    );
}
