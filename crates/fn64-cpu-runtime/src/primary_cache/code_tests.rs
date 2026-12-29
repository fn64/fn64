//! Which instructions run, as nemu64-test's instruction-cache tests check it.
//! Every word goes through the stepper, as in a session.
use super::*;
use crate::runtime::TlbEntryRaw;
use crate::step::{CodeAddress, PendingSlot, Stepped, SteppedWord};
use crate::BankId;

const CACHED: u64 = 0xffff_ffff_8000_0000;
const UNCACHED: u64 = 0xffff_ffff_a000_0000;
/// The same line of the instruction cache, another page.
const SAME_LINE: u64 = 0x4000;
const AT: u64 = 0x4120;

const INDEX_INVALIDATE: u8 = 0x00;
const INDEX_STORE_TAG: u8 = 0x08;
const HIT_INVALIDATE: u8 = 0x10;
const FILL: u8 = 0x14;
const HIT_WRITE_BACK: u8 = 0x18;
const DATA_HIT_WRITE_BACK: u8 = 0x19;

const V0: u8 = 2;

fn ori_v0(value: u16) -> u32 {
    0x3402_0000 | u32::from(value)
}

struct Cpu {
    ctx: RecompContext,
    storage: Vec<u8>,
}

impl Cpu {
    fn new() -> Self {
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Clear));
        cpi::reset_icache();
        select_exact(true);
        let mut ctx = RecompContext::new();
        ctx.initialize_invalid_tlb_entries();
        Self { ctx, storage: vec![0; 0x2_0000] }
    }

    fn patch(&mut self, physical: u64, word: u32) {
        self.storage[physical as usize..][..4].copy_from_slice(&word.to_ne_bytes());
    }

    fn ram(&self, physical: u64) -> u32 {
        u32::from_ne_bytes(self.storage[physical as usize..][..4].try_into().unwrap())
    }

    /// Run the word at `at`. Returns the cycles its fetch waited, and its branch
    /// if it is one.
    fn step(&mut self, at: u64) -> (u32, Option<PendingSlot>) {
        cpi::flush_predecessor();
        let mut mem = Rdram::new(&mut self.storage);
        let at = CodeAddress::new(at);
        let word = SteppedWord::fetch(&self.ctx, &mem, BankId::new(1), at).unwrap();
        let waited = word.issue(&self.ctx, &mem);
        match word.execute(&mut self.ctx, &mut mem) {
            Stepped::Branch(slot) => (waited, Some(slot)),
            Stepped::Done(_) => (waited, None),
        }
    }

    /// `$v0` after the ORI at `at` has run.
    fn run(&mut self, at: u64) -> u16 {
        self.ctx.set_r(V0, 0xdead);
        self.step(at);
        self.ctx.r(V0) as u16
    }

    /// Run `CACHE op, 0($a0)`, whose own line is far from the others.
    fn cache(&mut self, op: u8, operand: u64) {
        self.ctx.set_r(4, operand);
        self.patch(0x1_0f00, 0xbc80_0000 | u32::from(op) << 16);
        self.step(UNCACHED + 0x1_0f00);
    }
}

#[test]
fn an_old_instruction_runs_until_its_line_is_replaced() {
    for op in [INDEX_INVALIDATE, HIT_INVALIDATE, FILL] {
        let mut cpu = Cpu::new();
        cpu.patch(AT, ori_v0(1));
        assert_eq!(cpu.run(CACHED + AT), 1);
        cpu.patch(AT, ori_v0(2));
        assert_eq!((cpu.run(CACHED + AT), cpu.run(UNCACHED + AT)), (1, 2));
        cpu.cache(HIT_INVALIDATE, CACHED + AT + SAME_LINE);
        assert_eq!(cpu.run(CACHED + AT), 1, "another page is no hit");
        cpu.cache(op, CACHED + AT);
        assert_eq!(cpu.run(CACHED + AT), 2, "{op:#x}");
    }
    let mut cpu = Cpu::new();
    cpu.patch(AT, ori_v0(1));
    cpu.run(CACHED + AT);
    cpu.patch(AT, ori_v0(2));
    cpu.patch(AT + SAME_LINE, ori_v0(3));
    assert_eq!((cpu.run(CACHED + AT + SAME_LINE), cpu.run(CACHED + AT)), (3, 2));
}

#[test]
fn a_miss_reads_the_whole_line_and_nothing_beside_it() {
    let mut cpu = Cpu::new();
    let words = |first: u16| (0..16).map(move |nth| (AT - 32 + 4 * u64::from(nth), first + nth));
    words(0x100).for_each(|(at, value)| cpu.patch(at, ori_v0(value)));
    cpu.run(CACHED + AT + 12);
    words(0x200).for_each(|(at, value)| cpu.patch(at, ori_v0(value)));
    for (at, new) in words(0x200) {
        let old = at / 32 == AT / 32;
        assert_eq!(cpu.run(CACHED + at), if old { new - 0x100 } else { new }, "{at:#x}");
    }
}

/// The instruction cache does not look into the data cache.
#[test]
fn a_fill_reads_rdram_past_a_dirty_data_line() {
    let mut cpu = Cpu::new();
    cpu.patch(AT, ori_v0(1));
    // SW $a1, 0($a0)
    cpu.patch(0x1_0f04, 0xac85_0000);
    cpu.ctx.set_r(4, CACHED + AT);
    cpu.ctx.set_r32(5, ori_v0(2) as i32);
    cpu.step(UNCACHED + 0x1_0f04);
    cpu.cache(FILL, CACHED + AT);
    assert_eq!(cpu.run(CACHED + AT), 1);
    cpu.cache(DATA_HIT_WRITE_BACK, CACHED + AT);
    assert_eq!(cpu.run(CACHED + AT), 1);
    cpu.cache(FILL, CACHED + AT);
    assert_eq!(cpu.run(CACHED + AT), 2);
}

#[test]
fn hit_write_back_stores_the_whole_line_and_keeps_it() {
    let mut cpu = Cpu::new();
    cpu.patch(AT, ori_v0(1));
    cpu.patch(AT + 28, 7);
    cpu.run(CACHED + AT);
    for at in [AT, AT + 28, AT + 32] {
        cpu.patch(at, ori_v0(2));
    }
    cpu.cache(HIT_WRITE_BACK, CACHED + AT + SAME_LINE);
    assert_eq!((cpu.ram(AT), cpu.ram(AT + SAME_LINE)), (ori_v0(2), 0), "another page is no hit");
    cpu.cache(HIT_WRITE_BACK, CACHED + AT + 8);
    assert_eq!((cpu.ram(AT), cpu.ram(AT + 28), cpu.ram(AT + 32)), (ori_v0(1), 7, ori_v0(2)));
    assert_eq!(cpu.run(CACHED + AT), 1);
    cpu.patch(AT, ori_v0(3));
    cpu.cache(HIT_INVALIDATE, CACHED + AT);
    cpu.cache(HIT_WRITE_BACK, CACHED + AT);
    assert_eq!(cpu.ram(AT), ori_v0(3), "an invalid line is no hit");
}

#[test]
fn a_stored_tag_gives_the_bytes_of_a_line_to_another_page() {
    let mut cpu = Cpu::new();
    cpu.patch(AT, ori_v0(1));
    cpu.patch(AT + SAME_LINE, ori_v0(2));
    cpu.run(CACHED + AT);
    cpu.cache(HIT_INVALIDATE, CACHED + AT);
    cpu.ctx.cop0_tag_lo = ((AT + SAME_LINE) as u32 >> 12) << TAG_LO_PFN_SHIFT | TAG_LO_VALID;
    cpu.cache(INDEX_STORE_TAG, CACHED + AT);
    assert_eq!(cpu.run(CACHED + AT + SAME_LINE), 1);
}

/// The slot never runs, but its line is fetched.
#[test]
fn an_annulled_slot_fills_its_line() {
    let mut cpu = Cpu::new();
    let slot = AT + 32;
    // BNEL $0, $0: not taken.
    cpu.patch(slot - 4, 0x5400_0002);
    cpu.patch(slot, ori_v0(1));
    let pending = cpu.step(CACHED + slot - 4).1.expect("a branch");
    assert!(pending.annulled());
    let mem = Rdram::new(&mut cpu.storage);
    assert_eq!(pending.annulled_refill(&cpu.ctx, &mem), cpi::ICACHE_MISS_CYCLES);
    cpu.patch(slot, ori_v0(2));
    assert_eq!(cpu.run(CACHED + slot), 1);
}

#[test]
fn k0_and_the_page_decide_whether_a_fetch_is_cached() {
    let check = |cpu: &mut Cpu, at: u64, cached: bool, name: &str| {
        cpi::reset_icache();
        cpu.patch(AT, ori_v0(1));
        let first = if cached { cpi::ICACHE_MISS_CYCLES } else { cpi::UNCACHED_FETCH_EXTRA_CYCLES };
        assert_eq!(cpu.step(at).0, first, "{name}");
        cpu.patch(AT, ori_v0(2));
        assert_eq!(cpu.run(at), if cached { 1 } else { 2 }, "{name}");
        assert_eq!(cpi::icache_tags().iter().any(|&tag| tag != 0), cached, "{name}");
    };
    let mut cpu = Cpu::new();
    check(&mut cpu, CACHED + AT, true, "KSEG0");
    check(&mut cpu, UNCACHED + AT, false, "KSEG1");
    for coherency in 0..8 {
        let lo = 4 << 6 | coherency << 3 | 0b111;
        cpu.ctx.tlb_entries.write(0, TlbEntryRaw {
            page_mask: 0,
            entry_hi: 0,
            entry_lo0: lo,
            entry_lo1: lo,
        });
        check(&mut cpu, 0x120, coherency != 2, &format!("a page with C={coherency}"));
    }
    let config = cpu.ctx.read_cop0(16);
    cpu.ctx.write_cop0(16, config & !7 | 2);
    check(&mut cpu, CACHED + AT, false, "KSEG0 with K0=2");
    // Kernel mode with KX, then without it, where the low word picks the segment.
    cpu.ctx.cop0_status |= 1 << 7;
    check(&mut cpu, 0x9000_0000_0000_0000 + AT, false, "XKPHYS with C=2");
    check(&mut cpu, 0x9800_0000_0000_0000 + AT, true, "XKPHYS with C=3");
    cpu.ctx.cop0_status &= !(1 << 7);
    cpu.ctx.write_cop0(16, config & !7 | 3);
    check(&mut cpu, 0x1234_0000_8000_0000 + AT, true, "a wide KSEG0 address");
    check(&mut cpu, 0x1234_0000_a000_0000 + AT, false, "a wide KSEG1 address");
}

/// Status.RE swaps the words of a pair in the line as it does in RDRAM.
#[test]
fn a_reversed_fetch_finds_the_same_word_in_the_line() {
    let mut cpu = Cpu::new();
    let lo = 4 << 6 | 3 << 3 | 0b111;
    cpu.ctx.tlb_entries.write(0, TlbEntryRaw {
        page_mask: 0,
        entry_hi: 0,
        entry_lo0: lo,
        entry_lo1: lo,
    });
    cpu.patch(AT, ori_v0(1));
    cpu.patch(AT + 4, ori_v0(2));
    // RE in User mode.
    cpu.ctx.cop0_status = 1 << 25 | 0b10 << 3;
    assert_eq!((cpu.run(0x120), cpu.run(0x124)), (2, 1));
    cpu.patch(AT, ori_v0(3));
    cpu.patch(AT + 4, ori_v0(4));
    assert_eq!((cpu.run(0x120), cpu.run(0x124)), (2, 1));
}

#[test]
fn a_snapshot_keeps_the_old_instructions() {
    let mut cpu = Cpu::new();
    cpu.patch(AT, ori_v0(1));
    cpu.run(CACHED + AT);
    cpu.patch(AT, ori_v0(2));
    let (saved, tags) = (snapshot().unwrap(), cpi::icache_tags());
    cpu.cache(FILL, CACHED + AT);
    assert_ne!(snapshot().unwrap(), saved);
    restore(Some(&saved));
    cpi::restore_icache_tags(&tags);
    assert_eq!((snapshot().unwrap(), cpu.run(CACHED + AT)), (saved.clone(), 1));
    let mut short = saved;
    short.code_words.pop();
    assert!(!short.is_possible());
}

#[test]
#[should_panic(expected = "outside RDRAM")]
fn a_fill_from_outside_rdram_stops_the_run() {
    Cpu::new().cache(FILL, CACHED + 0x0400_0000);
}

#[test]
fn mi_repeat_is_not_consumed_by_an_instruction_writeback() {
    let mut cpu = Cpu::new();
    crate::runtime::set_mi_repeat_hook(|| panic!("instruction writeback consumed Repeat"));
    cpu.patch(AT, ori_v0(1));
    assert_eq!(cpu.run(CACHED + AT), 1);
    cpu.patch(AT, ori_v0(2));
    cpu.cache(HIT_WRITE_BACK, CACHED + AT);
    assert_eq!(cpu.ram(AT), ori_v0(1));
}
