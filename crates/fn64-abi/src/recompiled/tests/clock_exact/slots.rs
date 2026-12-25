//! Step 5b: a branch and its slot, on the stepper alone. The lanes step from
//! steps 6 and 7 on.
use super::stepper::{
    host_service_covers_the_interrupted_word, save_between_steps, wake_a_waiter_at, WOKEN_AT,
};
use super::*;

stepped!(
    s5b_an_interrupt_on_a_slot_names_the_branch,
    sweep(
        program!(XBRANCH, xbranch, xbranch_sparse, xbranch_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    s6_an_interrupt_on_a_slot_names_the_branch_dynamic,
    s7_an_interrupt_on_a_slot_names_the_branch_native,
    sweep(
        program!(XBRANCH, xbranch, xbranch_sparse, xbranch_fixed),
        Source::Pi,
        WHOLE
    )
);
stepped!(
    s5b_compare_on_a_slot_names_the_branch,
    sweep(
        program!(XBRANCH, xbranch, xbranch_sparse, xbranch_fixed),
        Source::Compare,
        WHOLE
    )
);
lanes!(
    s6_compare_on_a_slot_names_the_branch_dynamic,
    s7_compare_on_a_slot_names_the_branch_native,
    sweep(
        program!(XBRANCH, xbranch, xbranch_sparse, xbranch_fixed),
        Source::Compare,
        WHOLE
    )
);
stepped!(
    s5b_an_interrupt_on_a_jal_slot_keeps_the_link,
    sweep(
        program!(XJAL, xjal, xjal_sparse, xjal_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    s6_an_interrupt_on_a_jal_slot_keeps_the_link_dynamic,
    s7_an_interrupt_on_a_jal_slot_keeps_the_link_native,
    sweep(
        program!(XJAL, xjal, xjal_sparse, xjal_fixed),
        Source::Pi,
        WHOLE
    )
);
stepped!(
    s5b_an_interrupt_at_an_annulled_slot_waits_one_word,
    sweep(
        program!(XANNUL, xannul, xannul_sparse, xannul_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    s6_an_interrupt_at_an_annulled_slot_waits_one_word_dynamic,
    s7_an_interrupt_at_an_annulled_slot_waits_one_word_native,
    sweep(
        program!(XANNUL, xannul, xannul_sparse, xannul_fixed),
        Source::Pi,
        WHOLE
    )
);
stepped!(
    s5b_an_interrupt_in_a_chain_of_branches_names_the_last_one,
    sweep(
        program!(XCHAIN, xchain, xchain_sparse, xchain_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    s6_an_interrupt_in_a_chain_of_branches_names_the_last_one_dynamic,
    s7_an_interrupt_in_a_chain_of_branches_names_the_last_one_native,
    sweep(
        program!(XCHAIN, xchain, xchain_sparse, xchain_fixed),
        Source::Pi,
        WHOLE
    )
);
stepped!(
    s5b_an_interrupt_lands_on_its_own_word_in_mixed_code,
    sweep(
        program!(XMIXED, xmixed, xmixed_sparse, xmixed_fixed),
        Source::Pi,
        WHOLE
    )
);

/// Run to the handler: EPC, BD, ExcCode, t1 and ra there.
fn exception_of(lane: Lane, words: &[u32]) -> Option<(u32, bool, u32, u32, u32)> {
    let setup = Setup {
        status: 0,
        ..Setup::default()
    };
    let guest = Guest::boot(lane, &stepped_words(words), &setup)?;
    let taken = guest.taken().expect("the program raises an exception");
    Some((taken.epc, taken.slot, taken.code, taken.t1, taken.ra))
}

const NO_LINK: u32 = THREAD_RETURN_SENTINEL;
const SYSCALL: u32 = 0x0000_000c;
/// lui t0,0x8000 / ori t0,t0,low
fn t0_is(low: u32) -> [u32; 2] {
    [0x3c08_8000, 0x3508_0000 | low]
}

/// UM 6.4: what each exception of a branch or its slot leaves behind.
fn branch_exceptions(lane: Lane, report: &mut Report) {
    const TLB_LOAD: u32 = 2;
    const ADDRESS_LOAD: u32 = 4;
    const SYSCALL_CODE: u32 = 8;
    const COPROCESSOR: u32 = 11;
    const JAL: u32 = 0x0c00_0000 | (PC >> 2 & 0x03ff_ffff);
    const J: u32 = JAL ^ 0x0400_0000;
    const JALR: u32 = 0x0100_f809; // jalr ra,t0
    const JR: u32 = 0x0100_0008; // jr t0
    const MISS: u32 = 0x8de9_0000; // lw t1,0(t7), unmapped
    let [lui, ori] = t0_is(0x2002);
    let [_, ahead] = t0_is(0x2014);
    let cases: &[(&str, &[u32], _)] = &[
        (
            "BC1T with COP1 disabled",
            &[0, 0x4501_0001, ADDIU_T1],
            (PC + 4, false, COPROCESSOR, 0, NO_LINK),
        ),
        (
            "a fault in the slot of JAL",
            &[0, JAL | 4, MISS],
            (PC + 4, true, TLB_LOAD, 0, PC + 12),
        ),
        (
            "a fault in the slot of JALR",
            &[lui, ori, JALR, MISS],
            (PC + 8, true, TLB_LOAD, 0, PC + 16),
        ),
        (
            "SYSCALL in a slot",
            &[ADDIU_T1, 0x1000_0001, SYSCALL],
            (PC + 4, true, SYSCALL_CODE, 1, NO_LINK),
        ),
        (
            "JR to a misaligned address",
            &[lui, ori, JR, ADDIU_T1],
            (PC + 2, false, ADDRESS_LOAD, 1, NO_LINK),
        ),
        (
            "JALR to a misaligned address",
            &[lui, ori, JALR, ADDIU_T1],
            (PC + 2, false, ADDRESS_LOAD, 1, PC + 16),
        ),
        // The slot of the second jump is where the first one goes.
        (
            "SYSCALL in J in J",
            &[J | 4, J | 5, ADDIU_T1, ADDIU_T1, SYSCALL, ADDIU_T1],
            (PC + 4, true, SYSCALL_CODE, 0, NO_LINK),
        ),
        (
            "a fault in the slot of JAL in J",
            &[J | 4, JAL | 5, ADDIU_T1, ADDIU_T1, MISS, ADDIU_T1],
            (PC + 4, true, TLB_LOAD, 0, PC + 20),
        ),
        (
            "BC1T in J with COP1 disabled",
            &[J | 4, 0x4501_0001, ADDIU_T1, ADDIU_T1, ADDIU_T1],
            (PC, true, COPROCESSOR, 0, NO_LINK),
        ),
        (
            "J in BNE that is not taken",
            &[0x1400_0002, J | 4, ADDIU_T1, ADDIU_T1, SYSCALL],
            (PC + 16, false, SYSCALL_CODE, 1, NO_LINK),
        ),
        (
            "BNEL in J that is not taken",
            &[J | 3, 0x5400_0001, ADDIU_T1, ADDIU_T1, SYSCALL],
            (PC + 16, false, SYSCALL_CODE, 0, NO_LINK),
        ),
        (
            "ERET in J",
            &[J | 4, 0x4200_0018, ADDIU_T1, ADDIU_T1, ADDIU_T1],
            (0, false, TLB_LOAD, 0, NO_LINK),
        ),
        (
            "a slot that writes the register of its JR",
            &[lui, ahead, JR, 0x2508_0004, 0, SYSCALL, SYSCALL],
            (PC + 20, false, SYSCALL_CODE, 0, NO_LINK),
        ),
        (
            "a slot that writes the register of its BNE",
            &[0, 0x1409_0002, ADDIU_T1, SYSCALL, SYSCALL],
            (PC + 12, false, SYSCALL_CODE, 1, NO_LINK),
        ),
        (
            "BGEZAL that is not taken links too",
            &[0x2409_ffff, 0x0531_0002, 0, SYSCALL, SYSCALL],
            (PC + 12, false, SYSCALL_CODE, u32::MAX, PC + 12),
        ),
    ];
    for &(name, words, want) in cases {
        let Some(seen) = exception_of(lane, words) else {
            return;
        };
        report.check(name, seen, want);
    }
}
stepped_alone!(
    s5b_an_exception_of_a_branch_or_its_slot_is_exact,
    branch_exceptions
);

/// The native lane guards this branch already.
#[test]
fn s5b_a_branch_on_a_disabled_fpu_faults_in_the_dynamic_lane() {
    verify(DYNAMIC, |lane, report| {
        let seen = exception_of(lane, &[0, 0x4501_0001, ADDIU_T1]);
        report.check("BC1T", seen, Some((PC + 4, false, 11, 0, NO_LINK)));
    });
}

/// `branch` in the last word of a mapped page, with the next page invalid.
/// The code runs into it.
pub(super) fn at_the_end_of_a_page(lane: Lane, branch: u32, setup: &Setup) -> Option<Guest> {
    const FRAME: u32 = 0x7000;
    // t0 = the frame, valid and global / EntryLo0 / t0 = global / EntryLo1 /
    // EntryHi, PageMask, Index = 0 / tlbwi / nops / jr to the page's last word
    let enter = [
        0x3408_0000 | FRAME >> 6 | 0x1f,
        0x4088_1000,
        0x3408_0001,
        0x4088_1800,
        0x4080_5000,
        0x4080_2800,
        0x4080_0000,
        0x4200_0002,
        0,
        0,
        0x3408_0ffc,
        0x0100_0008,
        0,
    ];
    let guest = Guest::boot(lane, &stepped_words(&enter), setup)?;
    guest.put(0x8000_0000 | FRAME | 0xffc, branch);
    Some(guest)
}

/// An annulled slot drops its fetch fault, and the word after it faults
/// instead.
fn slot_on_an_invalid_page(lane: Lane, report: &mut Report) {
    const TLB_LOAD: u32 = 2;
    for (name, branch, want) in [
        ("BNE", 0x1400_0002, (0xffc, true, TLB_LOAD)),
        // The word after the slot faults, not the slot.
        ("BNEL", 0x5400_0002, (0x1004, false, TLB_LOAD)),
        // The branch faults before its slot is fetched.
        ("BC1T with COP1 disabled", 0x4501_0002, (0xffc, false, 11)),
    ] {
        let setup = Setup {
            status: 0,
            ..Setup::default()
        };
        let Some(guest) = at_the_end_of_a_page(lane, branch, &setup) else {
            return;
        };
        let seen = guest.taken().map(|t| (t.epc, t.slot, t.code));
        report.check(name, seen, Some(want));
    }
}
stepped_alone!(
    s5b_an_annulled_slot_drops_its_fetch_fault,
    slot_on_an_invalid_page
);

/// An annulled slot in a cold line pays the refill. Its own word has no
/// effect and no interlock, and the next word runs one cycle after it. In
/// uncached code the slot pays for its own fetch.
fn annulled_slot_in_a_cold_line(lane: Lane, report: &mut Report) {
    // bnel in the last word of the warm line; mfc0 t1,Count two after it.
    let tail = [0x5400_0002, ADDIU_T1, 0x4009_4800, SYSCALL];
    let words = [[0; 7].as_slice(), &tail].concat();
    let mut sum = 0;
    for entry in [0, 1] {
        let setup = Setup {
            entry,
            status: 0,
            warm: 8,
            ..Setup::default()
        };
        let Some(guest) = Guest::boot(lane, &stepped_words(&words), &setup) else {
            return;
        };
        sum += u64::from(guest.taken().unwrap().t1);
    }
    // MFC0 runs at 10 + REFILL, or one cycle earlier. Count is half of that.
    report.check("Count over both phases", sum, 9 + REFILL);

    let uncached = Program {
        at: 0xa000_2000,
        ..stepped_words(&tail)
    };
    let setup = Setup {
        status: 0,
        ..Setup::default()
    };
    let guest = Guest::boot(lane, &uncached, &setup).unwrap();
    // MFC0 is the third word, and each takes a cycle after its fetch.
    let runs = 3 * (u64::from(cpi::UNCACHED_FETCH_EXTRA_CYCLES) + 1);
    let count = u64::from(guest.taken().unwrap().t1);
    report.check("uncached Count", count, runs / 2);
}
stepped_alone!(
    s5b_an_annulled_slot_pays_its_refill,
    annulled_slot_in_a_cold_line
);

stepped!(
    s5b_a_save_never_splits_a_branch_from_its_slot,
    save_between_steps(
        program!(XBRANCH, xbranch, xbranch_sparse, xbranch_fixed),
        u32::MAX,
        40,
        // The branch, and twice the closing loop's.
        3
    )
);

/// Under HostKernel a thread that gives way at a slot starts again at the
/// branch, as after an interrupt there. The branch pays twice.
fn a_readied_thread_at_a_slot(lane: Lane, report: &mut Report) {
    let program = program!(XJAL, xjal, xjal_sparse, xjal_fixed);
    // JAL runs at 4 and its slot at 5.
    for (due, restarts_at) in [(4, 5), (5, 6), (6, 7)] {
        let setup = Setup {
            host_kernel: true,
            ..Setup::default()
        };
        let guest = Guest::boot(lane, &program, &setup).unwrap();
        wake_a_waiter_at(due);
        guest.run_to(restarts_at + 6);
        report.check(
            format_args!("due {due}"),
            (WOKEN_AT.get(), t1_of_parked_guest()),
            (Some(due + 1), 1),
        );
    }
}
stepped!(
    s5b_a_thread_that_gives_way_at_a_slot_repeats_the_branch,
    a_readied_thread_at_a_slot
);

/// JR to the address the thread was started with ends it after the slot.
fn thread_return(lane: Lane, report: &mut Report) {
    let words = [0, 0x03e0_0008, ADDIU_T1]; // jr ra
    let setup = Setup {
        status: 0,
        ..Setup::default()
    };
    let Some(_guest) = Guest::boot(lane, &stepped_words(&words), &setup) else {
        return;
    };
    for _ in 0..8 {
        crate::run_one_step();
    }
    let publications = copy_canonical_thread_publications_v1();
    let [CanonicalThreadPublicationV1::Returned { cpu, .. }] = publications.as_slice() else {
        panic!("the thread did not return: {publications:?}");
    };
    report.check("t1", cpu.gprs[T1], 1);
}
stepped_alone!(s5b_a_return_ends_the_thread_after_its_slot, thread_return);

// b +1 at cycle 2. Its slot starts again at the branch.
stepped_alone!(
    s5b_host_service_at_a_slot_repeats_the_branch,
    host_service_covers_the_interrupted_word(&[0, 0x1000_0001, ADDIU_T1], 2)
);
