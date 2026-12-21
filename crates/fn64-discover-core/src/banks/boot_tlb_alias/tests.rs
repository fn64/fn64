use super::*;
use crate::banks::{discover_boot_bank, BOOT_COPY_ROM_START, BOOT_COPY_SIZE};
use crate::{run_discovery_auto, DiscoveryStrategy};

// Minimal MIPS instruction encoders for clean-room synthetic fixtures.
const NOP: u32 = 0x0000_0000;
const TLBWI: u32 = 0x4200_0002;
const TLBWR: u32 = 0x4200_0006;
const BREAK: u32 = 0x0000_000d;

fn lui(rt: u32, imm: u16) -> u32 {
    (0x0f << 26) | (rt << 16) | u32::from(imm)
}
fn ori(rt: u32, rs: u32, imm: u16) -> u32 {
    (0x0d << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
}
fn addiu(rt: u32, rs: u32, imm: i16) -> u32 {
    (0x09 << 26) | (rs << 21) | (rt << 16) | u32::from(imm as u16)
}
fn addi(rt: u32, rs: u32, imm: i16) -> u32 {
    (0x08 << 26) | (rs << 21) | (rt << 16) | u32::from(imm as u16)
}
fn and_r(rd: u32, rs: u32, rt: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | 0x24
}
fn or_r(rd: u32, rs: u32, rt: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | 0x25
}
fn sltu(rd: u32, rs: u32, rt: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | 0x2b
}
fn srl(rd: u32, rt: u32, sa: u32) -> u32 {
    (rt << 16) | (rd << 11) | ((sa & 31) << 6) | 0x02
}
fn lw(rt: u32, base: u32, off: i16) -> u32 {
    (0x23 << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
}
fn sw(rt: u32, base: u32, off: i16) -> u32 {
    (0x2b << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
}
fn beq(rs: u32, rt: u32, off: i16) -> u32 {
    (0x04 << 26) | (rs << 21) | (rt << 16) | u32::from(off as u16)
}
fn bne(rs: u32, rt: u32, off: i16) -> u32 {
    (0x05 << 26) | (rs << 21) | (rt << 16) | u32::from(off as u16)
}
fn jal(target: u32) -> u32 {
    (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
}
fn jr(rs: u32) -> u32 {
    (rs << 21) | 0x08
}
fn jalr(rd: u32, rs: u32) -> u32 {
    (rs << 21) | (rd << 11) | 0x09
}
fn mfc0(rt: u32, cop0d: u32) -> u32 {
    (0x10 << 26) | (rt << 16) | (cop0d << 11)
}
fn mtc0(rt: u32, cop0d: u32) -> u32 {
    (0x10 << 26) | (0x04 << 21) | (rt << 16) | (cop0d << 11)
}

const ZERO: u32 = 0;
const AT: u32 = 1;
const V0: u32 = 2;
const A0: u32 = 4;
const A1: u32 = 5;
const A2: u32 = 6;
const A3: u32 = 7;
const T0: u32 = 8;
const T1: u32 = 9;
const T5: u32 = 13;
const T6: u32 = 14;
const T7: u32 = 15;
const T8: u32 = 24;
const T9: u32 = 25;
const SP: u32 = 29;
const RA: u32 = 31;

/// Build a minimal valid big-endian N64 ROM image with a known CIC-6102
/// IPL3 header (directly seeding `FactDb` for unit tests).
fn make_synthetic_rom_with_boot_words(
    entry_point: u32,
    placements: &[(u32, &[u32])],
) -> (NormalizedRom, FactDb) {
    let total_len = (BOOT_COPY_ROM_START + BOOT_COPY_SIZE) as usize;
    let mut bytes = vec![0u8; total_len];
    bytes[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    bytes[8..12].copy_from_slice(&entry_point.to_be_bytes());
    for &(va, words) in placements {
        assert!(va >= entry_point);
        let mut rom_off = BOOT_COPY_ROM_START as usize + (va - entry_point) as usize;
        for &word in words {
            bytes[rom_off..rom_off + 4].copy_from_slice(&word.to_be_bytes());
            rom_off += 4;
        }
    }
    let rom = crate::normalize(&bytes).expect("synthetic ROM normalizes");
    let mut db = FactDb::new();
    let mapping = db.insert(Fact::RomMapping {
        bank: BOOT_BANK.to_owned(),
        rom_space: RomAddressSpace::Physical,
        rom_start: BOOT_COPY_ROM_START,
        rom_end: BOOT_COPY_ROM_START + BOOT_COPY_SIZE,
        va_start: entry_point,
        va_end: entry_point + BOOT_COPY_SIZE,
    });
    let entry_addr = BankAddr::new(BOOT_BANK, entry_point);
    let entry_fact = db.insert(Fact::FunctionEntryClaim {
        target: entry_addr.clone(),
        detector: crate::facts::CandidateDetector::HardwareEntrypoint,
        evidence: crate::facts::FunctionEntryEvidence::RomHeaderEntrypoint,
        proposed_state: ProofState::Proven,
    });
    db.conclude(
        format!("bank:{BOOT_BANK}"),
        ProofState::Proven,
        vec![mapping],
        "synthetic_test_boot",
    )
    .unwrap();
    db.conclude(
        crate::facts::function_entry_subject(&entry_addr),
        ProofState::Proven,
        vec![entry_fact],
        "synthetic_test_boot_entry",
    )
    .unwrap();
    (rom, db)
}

/// Standard leaf helper mirroring libultra `osMapTLB(index, pageMask, vaddr, evenPaddr, oddPaddr, asid_flags)`
/// where `flags` has bits `[2:0]` (`7` -> `D=1, V=1, G=1`) and `-1` marks an invalid half-page.
fn os_map_tlb_helper_words() -> Vec<u32> {
    vec![
        lw(T8, SP, 16),          // +0x00: oddPaddr
        addi(T0, ZERO, 7),       // +0x04
        lw(T9, SP, 20),          // +0x08: flags
        addi(T7, ZERO, -1),      // +0x0c
        and_r(T9, T9, T0),       // +0x10
        ori(T9, T9, 0x0018),     // +0x14: C=3 (cached)
        mfc0(T0, 10),            // +0x18: save EntryHi
        mtc0(A0, 0),             // +0x1c: Index
        mtc0(A1, 5),             // +0x20: PageMask
        mtc0(A2, 10),            // +0x24: EntryHi
        beq(A3, T7, 5),          // +0x28 -> +0x40
        addi(T6, ZERO, 1),       // +0x2c: G=1, V=0
        srl(T5, A3, 6),          // +0x30
        or_r(T5, T5, T9),        // +0x34
        beq(ZERO, ZERO, 2),      // +0x38 -> +0x44
        mtc0(T5, 2),             // +0x3c: EntryLo0
        mtc0(T6, 2),             // +0x40: EntryLo0 = 1 (invalid, global)
        beq(T8, T7, 4),          // +0x44 -> +0x58
        mtc0(T6, 3),             // +0x48: EntryLo1 = 1 (invalid, global)
        srl(T5, T8, 6),          // +0x4c
        or_r(T5, T5, T9),        // +0x50
        mtc0(T5, 3),             // +0x54: EntryLo1
        TLBWI,                   // +0x58
        NOP,                     // +0x5c
        NOP,                     // +0x60
        mtc0(T0, 10),            // +0x64: restore EntryHi
        jr(RA),                  // +0x68
        NOP,                     // +0x6c
    ]
}

fn create_thread_fixture(pc: u32) -> [u32; 42] {
    let mut words = [0; 42];
    words[0] = 0x27bd_ffe8;
    words[2] = 0x0080_9821;
    words[7] = 0x2402_0001;
    words[8] = 0x00e0_4825;
    words[10] = 0xae62_0100;
    words[11] = 0xae63_0104;
    words[12] = 0xae62_0118;
    words[13] = 0xae62_0128;
    words[14] = 0xae65_0014;
    words[15] = 0xae60_0000;
    words[16] = 0xae60_0008;
    words[17] = 0xae66_011c;
    words[18] = 0xae68_0038;
    words[19] = 0xae69_003c;
    words[20] = 0xae64_012c;
    words[21] = 0xae60_0018;
    words[22] = 0xa662_0010;
    words[23] = 0xa660_0012;
    words[24] = 0x8fa2_002c;
    words[25] = 0xae62_0004;
    words[32] = 0x8fab_0028;
    words[34] = 0xae6a_00f0;
    words[35] = 0xae6b_00f4;
    words[38] = jal(pc + 0x1000);
    words[40] = jr(RA);
    words[41] = NOP;
    words
}

struct StubSpec {
    sp: u32,
    bss_range: Option<(u32, u32)>,
    unmap_start_index: i16,
    map_index: i16,
    page_mask: u32,
    vaddr: u32,
    even_paddr: u32,
    odd_paddr: u32,
    flags: i16,
    target_va: u32,
    use_tlbwr: bool,
    via_call: bool,
    set_concrete_entry_hi: Option<u32>,
}

fn build_stub_words(spec: &StubSpec, helper_va: u32) -> Vec<u32> {
    let mut w = Vec::new();
    w.push(lui(SP, (spec.sp >> 16) as u16));
    w.push(ori(SP, SP, (spec.sp & 0xffff) as u16));
    if let Some((bss_start, bss_end)) = spec.bss_range {
        w.push(lui(T0, (bss_start >> 16) as u16));
        w.push(ori(T0, T0, (bss_start & 0xffff) as u16));
        w.push(lui(T1, (bss_end >> 16) as u16));
        w.push(ori(T1, T1, (bss_end & 0xffff) as u16));
        w.push(beq(T0, T1, 5));
        w.push(NOP);
        // loop body:
        w.push(addiu(T0, T0, 4));
        w.push(sltu(AT, T0, T1));
        w.push(bne(AT, ZERO, -3));
        w.push(sw(ZERO, T0, -4));
    }
    if spec.unmap_start_index >= 0 {
        w.push(addiu(A0, ZERO, spec.unmap_start_index));
        let loop_idx = w.len() as i32;
        w.push(mfc0(T0, 10));
        w.push(mtc0(A0, 0));
        w.push(lui(T1, 0x8000));
        w.push(mtc0(T1, 10));
        w.push(mtc0(ZERO, 2));
        w.push(mtc0(ZERO, 3));
        w.push(NOP);
        w.push(if spec.use_tlbwr { TLBWR } else { TLBWI });
        w.push(NOP);
        w.push(mtc0(T0, 10));
        w.push(NOP);
        let branch_idx = w.len() as i32;
        let off = (loop_idx - (branch_idx + 1)) as i16;
        w.push(bne(A0, ZERO, off));
        w.push(addi(A0, A0, -1));
    }
    w.push(addiu(A0, ZERO, spec.map_index));
    w.push(lui(A1, (spec.page_mask >> 16) as u16));
    w.push(ori(A1, A1, (spec.page_mask & 0xffff) as u16));
    w.push(lui(A2, (spec.vaddr >> 16) as u16));
    w.push(ori(A2, A2, (spec.vaddr & 0xffff) as u16));
    if spec.even_paddr == u32::MAX {
        w.push(addiu(A3, ZERO, -1));
    } else {
        w.push(lui(A3, (spec.even_paddr >> 16) as u16));
        w.push(ori(A3, A3, (spec.even_paddr & 0xffff) as u16));
    }
    if spec.odd_paddr == u32::MAX {
        w.push(addiu(T1, ZERO, -1));
    } else {
        w.push(lui(T1, (spec.odd_paddr >> 16) as u16));
        w.push(ori(T1, T1, (spec.odd_paddr & 0xffff) as u16));
    }
    w.push(sw(T1, SP, 16));
    w.push(addiu(T0, ZERO, spec.flags));
    w.push(jal(helper_va));
    w.push(sw(T0, SP, 20));
    if let Some(eh) = spec.set_concrete_entry_hi {
        w.push(lui(T0, (eh >> 16) as u16));
        w.push(ori(T0, T0, (eh & 0xffff) as u16));
        w.push(mtc0(T0, 10));
    }
    w.push(lui(A0, (spec.target_va >> 16) as u16));
    w.push(ori(A0, A0, (spec.target_va & 0xffff) as u16));
    if spec.via_call {
        w.push(jalr(RA, A0));
    } else {
        w.push(jr(A0));
    }
    w.push(NOP);
    w.push(BREAK);
    w
}

#[test]
fn admits_complete_32_slot_global_odd_page_alias_clipped_before_bss() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0010_2000;
    let bss_start = 0x8005_0000;
    let bss_end = 0x8006_0000;

    let stub = build_stub_words(
        &StubSpec {
            sp: 0x8006_8000,
            bss_range: Some((bss_start, bss_end)),
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0000_0000,
            even_paddr: u32::MAX,
            odd_paddr: 0x0000_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![addiu(V0, ZERO, 42), jr(RA), NOP];

    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    let report = scan_boot_tlb_alias_banks(&rom, &mut db);
    assert_eq!(report.transfers_examined, 1);
    assert_eq!(report.admitted_banks, 1);

    let mappings = db.proven_rom_mappings();
    assert_eq!(mappings.len(), 2);
    let alias = mappings
        .iter()
        .find_map(|fact| match fact {
            Fact::RomMapping {
                bank,
                rom_start,
                rom_end,
                va_start,
                va_end,
                ..
            } if bank == "boot_tlb_alias_0" => Some((*rom_start, *rom_end, *va_start, *va_end)),
            _ => None,
        })
        .expect("admitted boot_tlb_alias_0 mapping");
    // Must start at 0x0010_0400 (phys 0x400) and clip strictly BEFORE BSS 0x0005_0000.
    assert_eq!(alias.0, BOOT_COPY_ROM_START);
    assert_eq!(alias.1, BOOT_COPY_ROM_START + (0x0005_0000 - 0x0000_0400));
    assert_eq!(alias.2, 0x0010_0400);
    assert_eq!(alias.3, 0x0015_0000);
}

#[test]
fn admits_complete_32_slot_even_and_odd_1mib_alias_without_bss() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x800a_81b0;
    let target_kuseg_va = 0x002a_81b0;

    let stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![addiu(V0, ZERO, 1), jr(RA), NOP];

    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    let report = scan_boot_tlb_alias_banks(&rom, &mut db);
    assert_eq!(report.admitted_banks, 1);

    let alias = db
        .proven_rom_mappings()
        .into_iter()
        .find_map(|fact| match fact {
            Fact::RomMapping {
                bank,
                va_start,
                va_end,
                rom_start,
                rom_end,
                ..
            } if bank == "boot_tlb_alias_0" => Some((*rom_start, *rom_end, *va_start, *va_end)),
            _ => None,
        })
        .expect("admitted alias");
    // Full 1 MiB boot bank mapped contiguously across the 0x0030_0000 page boundary.
    assert_eq!(alias.0, BOOT_COPY_ROM_START);
    assert_eq!(alias.1, BOOT_COPY_ROM_START + BOOT_COPY_SIZE);
    assert_eq!(alias.2, 0x0020_0400);
    assert_eq!(alias.3, 0x0030_0400);
}

#[test]
fn admits_non_global_mapping_when_entry_hi_asid_is_proven_concrete() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;

    let stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000, // ASID = 0
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 6, // D=1, V=1, G=0!
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: Some(0x0000_0000), // ASID = 0 matches!
        },
        helper_va,
    );
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];

    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    let report = scan_boot_tlb_alias_banks(&rom, &mut db);
    assert_eq!(report.admitted_banks, 1);

    // Mismatched ASID (1 vs 0) must fail closed.
    let mismatch_stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000, // ASID = 0
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 6, // G=0
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: Some(0x0000_0001), // ASID = 1 mismatches!
        },
        helper_va,
    );
    let (rom_mismatch, mut db_mismatch) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &mismatch_stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    assert_eq!(
        scan_boot_tlb_alias_banks(&rom_mismatch, &mut db_mismatch).admitted_banks,
        0
    );
}

#[test]
fn refuses_when_only_one_tlb_slot_is_written() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;

    let stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: -1, // 0..30 left unwritten -> only 1/32 proven
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];

    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    let report = scan_boot_tlb_alias_banks(&rom, &mut db);
    assert_eq!(report.transfers_examined, 1);
    assert_eq!(report.admitted_banks, 0);
    assert_eq!(db.proven_rom_mappings().len(), 1);
}

#[test]
fn refuses_when_31_of_32_slots_are_written() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;

    let stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 29, // slot 30 left unwritten!
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];

    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    let report = scan_boot_tlb_alias_banks(&rom, &mut db);
    assert_eq!(report.admitted_banks, 0);
}

#[test]
fn refuses_non_global_mapping_when_entry_hi_is_unknown() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;

    let stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 6, // G=0 while EntryHi was restored from unknown initial value
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];

    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    let report = scan_boot_tlb_alias_banks(&rom, &mut db);
    assert_eq!(report.admitted_banks, 0);
}

#[test]
fn refuses_when_bss_write_overlaps_target_physical() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;

    let stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: Some((0x8000_1800, 0x8000_3000)), // overwrites target_phys_va!
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];

    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    let report = scan_boot_tlb_alias_banks(&rom, &mut db);
    assert_eq!(report.admitted_banks, 0);
}

#[test]
fn refuses_unsupported_page_mask_and_tlbwr() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];

    // Unsupported PageMask = 0x0000_2000
    let bad_mask_stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x0000_2000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &bad_mask_stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);

    // TLBWR in loop
    let tlbwr_stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: true,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let (rom2, mut db2) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &tlbwr_stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    assert_eq!(scan_boot_tlb_alias_banks(&rom2, &mut db2).admitted_banks, 0);
}

#[test]
fn refuses_parked_slot_with_unsupported_or_non_canonical_page_mask() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0600;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];

    // Unsupported mask (0x0000_2000) and non-canonical reserved-bit masks
    // (0x0000_0001, 0x8000_0000) written into PageMask before parking slots
    // 0..=30 must fail closed even though slot 31 sets a valid PageMask.
    for bad_parked_mask in [0x0000_2000u32, 0x0000_0001, 0x8000_0000] {
        let mut stub = vec![
            lui(T0, (bad_parked_mask >> 16) as u16),
            ori(T0, T0, (bad_parked_mask & 0xffff) as u16),
            mtc0(T0, 5),
        ];
        stub.extend(build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        ));
        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(
            report.admitted_banks, 0,
            "parked invalid slot with bad PageMask {bad_parked_mask:#010x} must fail closed"
        );
    }

    // Conversely, a valid non-zero canonical PageMask (0x0000_6000) on a
    // parked invalid slot is preserved verbatim rather than substituted with 0.
    let valid_parked = ValidatedTlbSlot::from_recorded(RecordedTlbSlot {
        page_mask: SymVal::Concrete(0x0000_6000),
        entry_hi: SymVal::Concrete(0x8000_0000),
        entry_lo0: SymVal::Concrete(0),
        entry_lo1: SymVal::Concrete(0),
    })
    .expect("canonical 16 KiB PageMask on parked slot must validate");
    assert_eq!(
        valid_parked,
        ValidatedTlbSlot::ParkedInvalid {
            page_mask: 0x0000_6000,
            entry_hi: 0x8000_0000,
            entry_lo0: 0,
            entry_lo1: 0,
        }
    );
    let slots = [valid_parked; 32];
    let runtime = build_validated_runtime(&slots, 0);
    assert_eq!(runtime.tlb_entries[0].page_mask, 0x0000_6000);
}

#[test]
fn refuses_parked_slot_with_unknown_page_mask() {
    // Direct slot validator rejects unknown PageMask on parked invalid slots.
    assert_eq!(
        ValidatedTlbSlot::from_recorded(RecordedTlbSlot {
            page_mask: SymVal::Unknown,
            entry_hi: SymVal::Concrete(0x8000_0000),
            entry_lo0: SymVal::Concrete(0),
            entry_lo1: SymVal::Concrete(0),
        }),
        None
    );

    // End-to-end: writing an uninitialized GPR (`T5` = Unknown) into CP0
    // PageMask before `osUnmapTLBAll` poisons parked slots 0..=30 and fails
    // closed even though slot 31 sets a concrete valid PageMask.
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0600;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];

    let mut stub = vec![mtc0(T5, 5)];
    stub.extend(build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    ));
    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);
}

#[test]
fn refuses_out_of_range_or_unknown_wired_write_and_admits_valid_wired() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0600;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];
    let base_stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );

    // Out-of-range concrete CP0 Wired writes (`32` and `-1` -> `u32::MAX`)
    // trap in `RecompContext::write_cop0` and must fail closed.
    for bad_wired in [32i16, -1i16] {
        let mut stub = vec![addiu(T0, ZERO, bad_wired), mtc0(T0, 6)];
        stub.extend_from_slice(&base_stub);
        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(
            report.transfers_examined, 0,
            "out-of-range Wired write ({bad_wired}) must abort boot prefix evaluation"
        );
        assert_eq!(
            report.admitted_banks, 0,
            "out-of-range Wired write ({bad_wired}) must admit 0 banks"
        );
    }

    // Unknown/uninitialized GPR (`T5` = SymVal::Unknown) written to CP0 Wired
    // cannot be proven <= 31 and must fail closed.
    let mut unknown_stub = vec![mtc0(T5, 6)];
    unknown_stub.extend_from_slice(&base_stub);
    let (rom_unknown, mut db_unknown) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &unknown_stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    let report_unknown = scan_boot_tlb_alias_banks(&rom_unknown, &mut db_unknown);
    assert_eq!(report_unknown.transfers_examined, 0);
    assert_eq!(report_unknown.admitted_banks, 0);

    // Valid concrete CP0 Wired writes (`0` and `31`) still succeed.
    for valid_wired in [0i16, 31i16] {
        let mut stub = vec![addiu(T0, ZERO, valid_wired), mtc0(T0, 6)];
        stub.extend_from_slice(&base_stub);
        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(
            report.admitted_banks, 1,
            "valid Wired write ({valid_wired}) must still admit the alias bank"
        );
    }
}

#[test]
fn refuses_when_alias_semantic_root_discovery_fails_closed() {
    let alias_va_start = 0x0020_0400u32;
    let mut words = vec![NOP; 256];
    let target_idx = 0usize;
    let target_va = alias_va_start + (target_idx as u32) * 4;
    words[target_idx] = jr(RA);
    words[target_idx + 1] = NOP;
    // Two identical `osCreateThread` bodies inside `alias_bytes` force
    // `derive_boot_authority_roots` to fail with `AmbiguousOsCreateThreadBinding`.
    let first_idx = 16usize;
    let second_idx = 128usize;
    words[first_idx..first_idx + 42]
        .copy_from_slice(&create_thread_fixture(alias_va_start + (first_idx as u32) * 4));
    words[second_idx..second_idx + 42]
        .copy_from_slice(&create_thread_fixture(alias_va_start + (second_idx as u32) * 4));
    let alias_bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    let alias_va_end = alias_va_start + alias_bytes.len() as u32;

    assert!(
        derive_boot_authority_roots(&alias_bytes, alias_va_start, alias_va_end, target_va)
            .is_none(),
        "fixture must trigger failed semantic-root discovery on alias_bytes"
    );
    assert!(
        !verify_alias_view_gate7(
            "boot_tlb_alias_0",
            &alias_bytes,
            alias_va_start,
            alias_va_end,
            target_va,
        ),
        "Gate 7 must fail closed when derive_boot_authority_roots returns None"
    );

    // End-to-end check: placing the same ambiguous `osCreateThread` pair into
    // a complete-32-slot boot ROM admits 0 banks.
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;
    let stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];
    let ct1 = create_thread_fixture(0x8000_3000);
    let ct2 = create_thread_fixture(0x8000_3400);
    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
            (0x8000_3000, &ct1),
            (0x8000_3400, &ct2),
        ],
    );
    assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);
}

#[test]
fn refuses_unclean_decode_at_alias_target() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;

    let stub = build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    );
    let helper = os_map_tlb_helper_words();
    // Reserved / invalid opcode word at target
    let bad_target = vec![0xffff_ffff];

    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &bad_target),
        ],
    );
    assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);
}

#[test]
fn refuses_self_modifying_boot_prefix_write() {
    let entry = 0x8000_0400;
    let helper_va = 0x8000_0500;
    let target_phys_va = 0x8000_2000;
    let target_kuseg_va = 0x0020_2000;

    let mut stub = vec![
        lui(T0, 0x8000),
        ori(T0, T0, 0x0400),
        sw(ZERO, T0, 0), // overwrites executed entry_point word!
    ];
    stub.extend(build_stub_words(
        &StubSpec {
            sp: 0x803f_ffc0,
            bss_range: None,
            unmap_start_index: 30,
            map_index: 31,
            page_mask: 0x001f_e000,
            vaddr: 0x0020_0000,
            even_paddr: 0x0000_0000,
            odd_paddr: 0x0010_0000,
            flags: 7,
            target_va: target_kuseg_va,
            use_tlbwr: false,
            via_call: true,
            set_concrete_entry_hi: None,
        },
        helper_va,
    ));
    let helper = os_map_tlb_helper_words();
    let target_fn = vec![jr(RA), NOP];

    let (rom, mut db) = make_synthetic_rom_with_boot_words(
        entry,
        &[
            (entry, &stub),
            (helper_va, &helper),
            (target_phys_va, &target_fn),
        ],
    );
    assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);
}

#[test]
fn span_set_clips_around_multiple_written_ranges() {
    let mut spans = SpanSet::default();
    spans.insert(0x0000_1000, 0x0000_1004);
    spans.insert(0x0000_1004, 0x0000_1008);
    spans.insert(0x0005_0000, 0x0006_0000);
    assert_eq!(spans.spans, vec![(0x1000, 0x1008), (0x5_0000, 0x6_0000)]);
    assert_eq!(
        spans.maximal_unwritten_subspan(0x0400, 0x10_0400, 0x2000),
        Some((0x1008, 0x5_0000))
    );
    assert_eq!(
        spans.maximal_unwritten_subspan(0x0400, 0x10_0400, 0x1004),
        None
    );
}

#[test]
fn refuses_unproven_boot_bank_without_panicking() {
    let total_len = (BOOT_COPY_ROM_START + BOOT_COPY_SIZE) as usize;
    let mut bytes = vec![0u8; total_len];
    bytes[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    bytes[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
    let rom = crate::normalize(&bytes).unwrap();
    let mut db = FactDb::new();
    let _ = discover_boot_bank(&rom, &mut db);
    assert_eq!(
        db.conclusion("bank:boot").unwrap().state,
        ProofState::Open
    );
    assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);
    let auto = run_discovery_auto(&bytes).unwrap();
    assert_eq!(auto.selected, DiscoveryStrategy::BootBankOpen);
}
