use super::*;
use FlowRefusal as R;
use FlowValue::{Entry, Known, Unknown};

const BASE: u32 = 0x8000_1000;
const STACK: u32 = 0x8020_0000;
const CONTINUATION: u32 = 0x8000_0f00;
const NOP: u32 = 0;
const V0: Reg = 2;
const A0: Reg = 4;
const T0: Reg = 8;
const T1: Reg = 9;
const T2: Reg = 10;
const T3: Reg = 11;
const S0: Reg = 16;

fn imm(op: u32, rs: Reg, rt: Reg, value: i16) -> u32 {
    (op << 26) | (u32::from(rs) << 21) | (u32::from(rt) << 16) | u32::from(value as u16)
}
fn special(rs: Reg, rt: Reg, rd: Reg, funct: u32) -> u32 {
    (u32::from(rs) << 21) | (u32::from(rt) << 16) | (u32::from(rd) << 11) | funct
}
fn lui(rt: Reg, value: u16) -> u32 {
    imm(0x0f, 0, rt, value as i16)
}
fn addiu(rt: Reg, rs: Reg, value: i16) -> u32 {
    imm(0x09, rs, rt, value)
}
fn ori(rt: Reg, rs: Reg, value: u16) -> u32 {
    imm(0x0d, rs, rt, value as i16)
}
fn sw(rt: Reg, base: Reg, off: i16) -> u32 {
    imm(0x2b, base, rt, off)
}
fn sb(rt: Reg, base: Reg, off: i16) -> u32 {
    imm(0x28, base, rt, off)
}
fn lw(rt: Reg, base: Reg, off: i16) -> u32 {
    imm(0x23, base, rt, off)
}
fn jr(rs: Reg) -> u32 {
    special(rs, 0, 0, 0x08)
}
fn jal(index: u32) -> u32 {
    (0x03 << 26) | ((pc(index) >> 2) & 0x03ff_ffff)
}
fn pc(index: u32) -> u32 {
    BASE + 4 * index
}

fn entry() -> FlowEntry {
    FlowEntry::new(BASE, STACK, CONTINUATION).unwrap()
}

fn run_with(
    words: &[u32],
    entry: &FlowEntry,
    protected: &[PhysRange],
    max_steps: u32,
) -> Result<FlowProof, FlowRefusal> {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
    let image = FlowImage::new(BASE, &bytes).unwrap();
    follow_exact_call(image, entry, protected, FlowBudget { max_steps })
}

fn run(words: &[u32]) -> Result<FlowProof, FlowRefusal> {
    run_with(words, &entry(), &[], 1_000)
}

fn refused(words: &[u32]) -> FlowRefusal {
    run(words).unwrap_err()
}

fn range(start: u32, end: u32) -> PhysRange {
    PhysRange::new(start, end).unwrap()
}

fn unknown_load(index: u32, physical: u32) -> FlowRefusal {
    R::UnknownLoad {
        pc: pc(index),
        physical,
    }
}

fn protected_store(store: PhysRange, protected: PhysRange) -> FlowRefusal {
    R::ProtectedStore {
        pc: pc(1),
        store,
        protected,
    }
}

/// Spills `ra` and `s0`, calls a leaf that stores through a KSEG1 base built in
/// the `jal` delay slot, reloads, and returns.
fn frame_program(save: u32, restore: u32) -> Vec<u32> {
    vec![
        addiu(29, 29, -16),
        sw(31, 29, 12),
        save,
        lui(S0, 0xa010),
        jal(10),
        ori(A0, S0, 0x20),
        restore,
        lw(31, 29, 12),
        jr(31),
        addiu(29, 29, 16),
        addiu(V0, 0, 0x55),
        jr(31),
        sw(V0, A0, 0),
    ]
}

fn baseline() -> Vec<u32> {
    frame_program(sw(S0, 29, 8), lw(S0, 29, 8))
}

#[test]
fn baseline_call_restores_saved_registers_and_reports_physical_effects() {
    let proof = run(&baseline()).expect("exact return");
    assert_eq!((proof.steps, proof.lowest_sp), (13, STACK - 16));
    assert_eq!(proof.gprs[usize::from(S0)], Entry(S0));
    assert_eq!(proof.gprs[29], Known(STACK));
    assert_eq!(proof.gprs[31], Known(CONTINUATION));
    assert_eq!(proof.gprs[usize::from(V0)], Known(0x55));
    let mut frame = entry_word(S0).to_vec();
    frame.extend(CONTINUATION.to_be_bytes().map(FlowByte::Known));
    let leaf = [0, 0, 0, 0x55].map(FlowByte::Known).to_vec();
    let expected = [
        (range(0x10_0020, 0x10_0024), leaf),
        (range(0x1f_fff8, 0x20_0000), frame),
    ];
    let effects: Vec<_> = proof
        .effects
        .into_iter()
        .map(|e| (e.range, e.bytes))
        .collect();
    assert_eq!(effects, expected);

    assert!(run_with(&baseline(), &entry(), &[], 13).is_ok());
    for max_steps in [0, 12] {
        let refusal = run_with(&baseline(), &entry(), &[], max_steps).unwrap_err();
        assert_eq!(refusal, R::BudgetExhausted { steps: max_steps });
    }
}

#[test]
fn saved_register_must_come_back_from_its_own_full_word_slot() {
    let clobbered = |value| R::CalleeSavedClobbered { reg: S0, value };
    let wrong_slot = frame_program(sw(S0, 29, 8), lw(S0, 29, 12));
    assert_eq!(refused(&wrong_slot), clobbered(Known(CONTINUATION)));
    let never_restored = frame_program(sw(S0, 29, 8), NOP);
    assert_eq!(refused(&never_restored), clobbered(Known(0xa010_0000)));
    let half_reload = frame_program(sw(S0, 29, 8), imm(0x21, 29, S0, 8));
    assert_eq!(refused(&half_reload), clobbered(Unknown));
    let half_spill = frame_program(imm(0x29, 29, S0, 8), lw(S0, 29, 8));
    assert_eq!(refused(&half_spill), unknown_load(6, 0x1f_fffa));

    let mut stack_left_low = baseline();
    stack_left_low[9] = NOP;
    let value = Known(STACK - 16);
    let got = refused(&stack_left_low);
    assert_eq!(got, R::CalleeSavedClobbered { reg: 29, value });
}

#[test]
fn or_is_not_addition_for_known_or_entry_bases() {
    let words = [
        lui(T0, 0x8010),
        ori(T0, T0, 3),
        ori(T1, T0, 1),
        addiu(T2, T0, 1),
        addiu(T3, 0, 0x11),
        sb(T3, T1, 0),
        addiu(T3, 0, 0x22),
        sb(T3, T2, 0),
        jr(31),
        NOP,
    ];
    let proof = run(&words).unwrap();
    let bytes = vec![FlowByte::Known(0x11), FlowByte::Known(0x22)];
    assert_eq!(
        proof.effects,
        [MemoryEffect {
            range: range(0x10_0003, 0x10_0005),
            bytes
        }]
    );

    let symbolic = [ori(T1, A0, 1), sw(0, T1, 0), jr(31), NOP];
    assert_eq!(refused(&symbolic), R::UnknownOperand { pc: pc(1), reg: T1 });
}

#[test]
fn delay_slots_execute_after_operands_are_read() {
    let mult = special(T0, T1, 0, 0x18);
    let (base, bump) = (ori(T0, T0, 0x1010), addiu(T0, T0, 8));
    let jump = [lui(T0, 0x8000), base, jr(T0), bump, jr(31), NOP, mult];
    let proof = run(&jump).expect("pre-delay jump target");
    assert_eq!(proof.gprs[usize::from(T0)], Known(pc(6)));

    let (end, store, back, step) = (
        addiu(T1, T0, 8),
        sw(T1, T0, 0),
        imm(0x05, T0, T1, -2),
        addiu(T0, T0, 4),
    );
    let delay_increment = [lui(T0, 0x8010), end, store, back, step, jr(31), NOP];
    let proof = run(&delay_increment).expect("bounded loop");
    assert_eq!(proof.steps, 13);
    let ranges: Vec<_> = proof.effects.iter().map(|effect| effect.range).collect();
    assert_eq!(ranges, [range(0x10_0000, 0x10_000c)]);

    let got = refused(&[jr(31), imm(0x04, 0, 0, 1), NOP]);
    assert_eq!(got, R::ControlInDelaySlot { pc: pc(1) });
}

#[test]
fn return_continuation_requires_the_link_to_be_preserved() {
    let unsaved_link = [jal(4), NOP, jr(31), NOP, jr(31), NOP];
    let refusal = run_with(&unsaved_link, &entry(), &[], 100).unwrap_err();
    assert_eq!(refusal, R::BudgetExhausted { steps: 100 });
    let got = refused(&[jr(A0), NOP]);
    assert_eq!(got, R::UnknownOperand { pc: pc(0), reg: A0 });
    let outside = entry().with_gpr(A0, 0x8000_2000).unwrap();
    let refusal = run_with(&[jr(A0), NOP], &outside, &[], 10).unwrap_err();
    assert_eq!(refusal, R::FetchOutsideImage { pc: 0x8000_2000 });
    let word = special(T0, 0, T0, 0x09);
    assert_eq!(
        refused(&[word, NOP]),
        R::UnmodeledInstruction { pc: pc(0), word }
    );

    let stray = |words: &[u32], ra: u32, t0: u32| {
        let entry = FlowEntry::new(BASE, STACK, ra).unwrap();
        let got = run_with(words, &entry.with_gpr(T0, t0).unwrap(), &[], 10);
        assert_eq!(got.unwrap_err(), R::StrayContinuation { pc: ra });
    };
    stray(&[NOP, NOP], pc(2), 0);
    stray(&[NOP, NOP, imm(0x04, 0, 0, -3), NOP], pc(3), 0);
    stray(&[NOP, imm(0x04, 0, 0, -3), NOP], pc(0) - 4, 0);
    stray(&[jr(T0), NOP], CONTINUATION, CONTINUATION);
    stray(&[special(T0, 0, T1, 0x09), NOP], CONTINUATION, CONTINUATION);
    stray(&[special(T0, 0, 31, 0x09), NOP], CONTINUATION, CONTINUATION);
}

#[test]
fn reserved_encoding_fields_must_be_zero() {
    let alu = [0x04, 0x06, 0x07, 0x21, 0x2b].map(|f| special(T0, T0, T1, f));
    let [sll, srl, sra] = [0x00, 0x02, 0x03].map(|f| special(0, T0, T1, f) | 1 << 6);
    let [blez, bgtz] = [0x06, 0x07].map(|op| imm(op, 0, 0, 0));
    let jalr = special(T0, 0, T1, 0x09);
    let [rs, rt, rd, sa] = [21, 16, 11, 6].map(|at| 0x1f << at);
    let cases = [
        (rs, vec![sll, srl, sra, lui(T1, 1)]),
        (rt, vec![jr(T0), jalr, blez, bgtz]),
        (rd, vec![jr(T0)]),
        (sa, [&alu[..], &[jr(T0), jalr]].concat()),
    ];
    let program = |word| [lui(T0, 0x8000), ori(T0, T0, 0x1010), word, NOP, jr(31), NOP];
    for (field, words) in cases {
        for valid in words {
            assert!(run(&program(valid)).is_ok(), "{valid:#010x}");
            for bit in (0..32).map(|b| field & 1 << b).filter(|&bit| bit != 0) {
                let word = valid | bit;
                let got = refused(&program(word));
                assert_eq!(got, R::UnmodeledInstruction { pc: pc(2), word });
            }
        }
    }
}

#[test]
fn stack_pointer_is_checked_after_every_step_even_if_restored() {
    let (copy, restore) = (special(29, 0, T0, 0x25), special(T0, 0, 29, 0x25));
    let add = |rt| special(29, rt, 29, 0x21);
    let cases = [
        ([addiu(29, 29, -4), NOP], 1, Known(STACK - 4)),
        ([add(A0), NOP], 1, Unknown),
        ([lui(T1, 0x2000), add(T1)], 2, Known(STACK | 0x2000_0000)),
        ([lui(T1, 0x0061), add(T1)], 2, Known(STACK + 0x0061_0000)),
    ];
    for ([first, second], at, value) in cases {
        let got = refused(&[copy, first, second, restore, jr(31), NOP]);
        assert_eq!(got, R::StackPointer { pc: pc(at), value });
    }
}

#[test]
fn kseg_aliases_share_physical_bytes_and_protection() {
    let (kseg0_store, kseg1_load) = (sw(T1, T0, 4), lw(V0, T2, 4));
    let round_trip = [
        lui(T0, 0x8010),
        addiu(T1, 0, 0x1234),
        kseg0_store,
        lui(T2, 0xa010),
        jr(31),
        kseg1_load,
    ];
    let proof = run(&round_trip).expect("alias round trip");
    assert_eq!(proof.gprs[usize::from(V0)], Known(0x1234));
    let from_kseg1 = FlowEntry::new(0xa000_1000, STACK, CONTINUATION).unwrap();
    assert!(run_with(&round_trip, &from_kseg1, &[], 10).is_ok());

    let store_at = |hi: u16, off: i16| [lui(T0, hi), sw(0, T0, off), jr(31), NOP];
    let (store, image) = (range(0x100c, 0x1010), range(0x1000, 0x1010));
    let got = refused(&store_at(0xa000, 0x100c));
    assert_eq!(got, protected_store(store, image));
    let backing = range(0x30_0003, 0x30_0100);
    let got = run_with(&store_at(0xa030, 0), &entry(), &[backing], 10).unwrap_err();
    assert_eq!(got, protected_store(range(0x30_0000, 0x30_0004), backing));
    for (hi, vaddr) in [(0x0010, 0x0010_0000), (0xa460, 0xa460_0000)] {
        let got = refused(&store_at(hi, 0));
        assert_eq!(got, R::UnmappedAccess { pc: pc(1), vaddr });
    }
}

#[test]
fn partial_and_wide_accesses_refuse_or_lose_identity() {
    let byte_then_word = [lui(T0, 0x8010), sb(0, T0, 0), jr(31), lw(V0, T0, 0)];
    assert_eq!(refused(&byte_then_word), unknown_load(3, 0x10_0001));
    let vaddr = 0x8010_0001;
    let got = refused(&[lui(T0, 0x8010), imm(0x29, T0, 0, 1), jr(31), NOP]);
    assert_eq!(got, R::UnalignedAccess { pc: pc(1), vaddr });

    let (spill, lbu, sb_entry) = (sw(S0, T0, 0), imm(0x24, T0, V0, 3), sb(S0, T0, 4));
    let proof = run(&[lui(T0, 0x8010), spill, lbu, sb_entry, jr(31), NOP]).unwrap();
    assert_eq!(proof.gprs[usize::from(V0)], Unknown);
    assert_eq!(proof.effects[0].bytes[4], FlowByte::Unknown);

    let (sd, swl, ld) = (
        imm(0x3f, T0, S0, 0),
        imm(0x2a, T0, S0, 0),
        imm(0x37, T0, S0, 0),
    );
    for word in [sd, swl, ld] {
        let got = refused(&[lui(T0, 0x8010), word, jr(31), NOP]);
        assert_eq!(got, R::UnmodeledInstruction { pc: pc(1), word });
    }
}

#[test]
fn unmodeled_effects_traps_and_unknown_conditions_refuse() {
    let mtc0 = 0x4080_0000 | (u32::from(T0) << 16) | (10 << 11);
    let (mult, beql, addi) = (
        special(T0, T1, 0, 0x18),
        imm(0x14, T0, T1, 1),
        imm(0x08, T0, T1, 1),
    );
    let (syscall, tlbwi, sync, reserved) = (0x0000_000c, 0x4200_0002, 0x0000_000f, 0xec00_0000);
    for word in [mtc0, mult, beql, addi, syscall, tlbwi, sync, reserved] {
        let got = refused(&[word, NOP, jr(31), NOP]);
        assert_eq!(got, R::UnmodeledInstruction { pc: pc(0), word });
    }
    let got = refused(&[imm(0x05, A0, 0, 2), NOP, jr(31), NOP]);
    assert_eq!(got, R::UnknownOperand { pc: pc(0), reg: A0 });
    assert!(run(&[imm(0x04, A0, A0, 2), NOP, NOP, jr(31), NOP]).is_ok());
}

#[test]
fn malformed_inputs_are_unrepresentable() {
    use InputDefect as D;
    let image = |va: u32, len: usize| FlowImage::new(va, &vec![0; len]).err();
    assert_eq!(image(BASE, 0), Some(D::ImageEmpty));
    assert_eq!(image(BASE + 2, 4), Some(D::ImageUnaligned));
    assert_eq!(image(0x0000_1000, 4), Some(D::ImageNotDirectMapped));
    assert_eq!(image(0x807f_fffc, 8), Some(D::ImageOutsideRdram));
    let entry_error = |sp: u32, ra: u32| FlowEntry::new(BASE, sp, ra).err();
    for sp in [STACK + 4, 0x0020_0000, 0x8090_0000] {
        assert_eq!(entry_error(sp, CONTINUATION), Some(D::StackPointer));
    }
    for ra in [CONTINUATION + 2, BASE, 0, 0xa460_0000] {
        assert_eq!(entry_error(STACK, ra), Some(D::ReturnAddress));
    }
    for reg in [0, 29, 31, 32] {
        let got = entry().with_gpr(reg, 1).err();
        assert_eq!(got, Some(D::RegisterIndex { reg }));
    }
    assert_eq!(PhysRange::new(4, 4), None);
    assert_eq!(PhysRange::new(0, RDRAM_BYTES + 1), None);
}
