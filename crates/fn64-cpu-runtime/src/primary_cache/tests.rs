//! The rules of each operation as nemu64-test checks them on hardware, then all
//! of them at random against a second model that works byte by byte.
use super::*;
use crate::runtime::TlbEntryRaw;

const CACHED: u64 = 0xffff_ffff_8000_0000;
const UNCACHED: u64 = 0xffff_ffff_a000_0000;
/// The same line of the cache, another page.
const SAME_LINE: u64 = 0x2000;
const AT: u64 = 0x4120;

const INDEX_WRITE_BACK_INVALIDATE: u8 = 0x01;
const INDEX_LOAD_TAG: u8 = 0x05;
const INDEX_STORE_TAG: u8 = 0x09;
const CREATE_DIRTY_EXCLUSIVE: u8 = 0x0D;
const HIT_INVALIDATE: u8 = 0x11;
const HIT_WRITE_BACK_INVALIDATE: u8 = 0x15;
const HIT_WRITE_BACK: u8 = 0x19;

struct Machine {
    ctx: RecompContext,
    caches: Box<PrimaryCaches>,
    storage: Vec<u8>,
}

impl Machine {
    fn new() -> Self {
        let mut ctx = RecompContext::new();
        ctx.initialize_invalid_tlb_entries();
        Self {
            ctx,
            caches: PrimaryCaches::cold(),
            storage: vec![0; 0x2_0000],
        }
    }

    fn bus<R>(&mut self, run: impl FnOnce(&mut RecompContext, &mut CachedBus<'_, '_, '_>) -> R) -> R {
        let mut rdram = Rdram::new(&mut self.storage);
        run(&mut self.ctx, &mut self.caches.before(&mut rdram))
    }

    fn lw(&mut self, vaddr: u64) -> u32 {
        self.bus(|ctx, bus| bus.try_load_w_translated(ctx, vaddr)).unwrap() as u32
    }

    fn sw(&mut self, vaddr: u64, value: u32) {
        self.bus(|ctx, bus| bus.try_store_w_translated(ctx, vaddr, value)).unwrap();
    }

    fn cache(&mut self, op: u8, vaddr: u64) {
        self.bus(|ctx, bus| bus.cache_instruction(ctx, op, vaddr, None)).unwrap();
    }

    fn tag(&mut self, vaddr: u64) -> u32 {
        self.cache(INDEX_LOAD_TAG, vaddr);
        self.ctx.cop0_tag_lo
    }

    fn set_tag(&mut self, vaddr: u64, tag_lo: u32) {
        self.ctx.cop0_tag_lo = tag_lo;
        self.cache(INDEX_STORE_TAG, vaddr);
    }

    /// Write RDRAM as a device does.
    fn dma(&mut self, physical: u64, value: u32) {
        self.storage[physical as usize..][..4].copy_from_slice(&value.to_ne_bytes());
    }

    fn ram(&self, physical: u64) -> u32 {
        u32::from_ne_bytes(self.storage[physical as usize..][..4].try_into().unwrap())
    }
}

#[test]
fn a_store_stays_in_its_line_until_another_page_needs_it() {
    let mut cpu = Machine::new();
    cpu.dma(AT + 4, 0x1111_1111);
    cpu.sw(CACHED + AT, 7);
    assert_eq!((cpu.lw(CACHED + AT), cpu.lw(CACHED + AT + 4)), (7, 0x1111_1111));
    assert_eq!((cpu.lw(UNCACHED + AT), cpu.ram(AT)), (0, 0));
    // A load pushes it out too.
    assert_eq!(cpu.lw(CACHED + AT + SAME_LINE), 0);
    assert_eq!((cpu.ram(AT), cpu.ram(AT + 4)), (7, 0x1111_1111));
}

#[test]
fn a_clean_line_is_dropped_and_not_written() {
    let mut cpu = Machine::new();
    assert_eq!(cpu.lw(CACHED + AT), 0);
    cpu.dma(AT, 9);
    assert_eq!(cpu.lw(CACHED + AT), 0, "DMA does not reach the line");
    cpu.lw(CACHED + AT + SAME_LINE);
    assert_eq!((cpu.ram(AT), cpu.lw(CACHED + AT)), (9, 9));
}

#[test]
fn an_uncached_store_does_not_reach_the_line() {
    let mut cpu = Machine::new();
    cpu.sw(CACHED + AT, 1);
    cpu.sw(UNCACHED + AT, 2);
    assert_eq!((cpu.lw(CACHED + AT), cpu.lw(UNCACHED + AT)), (1, 2));
}

#[test]
fn hit_write_back_leaves_a_clean_valid_line() {
    let mut cpu = Machine::new();
    cpu.sw(CACHED + AT, 5);
    cpu.cache(HIT_WRITE_BACK, CACHED + AT + SAME_LINE);
    assert_eq!(cpu.ram(AT), 0, "another page is no hit");
    cpu.cache(HIT_WRITE_BACK, CACHED + AT);
    assert_eq!(cpu.ram(AT), 5);
    cpu.dma(AT, 6);
    cpu.cache(HIT_WRITE_BACK, CACHED + AT);
    assert_eq!((cpu.ram(AT), cpu.lw(CACHED + AT)), (6, 5));
}

#[test]
fn invalid_lines_keep_their_bytes_and_whether_they_were_dirty() {
    for (op, written) in [
        (HIT_INVALIDATE, 0),
        (HIT_WRITE_BACK_INVALIDATE, 5),
        (INDEX_WRITE_BACK_INVALIDATE, 5),
    ] {
        let mut cpu = Machine::new();
        cpu.sw(CACHED + AT, 5);
        cpu.cache(op, CACHED + AT);
        assert_eq!((cpu.ram(AT), cpu.tag(CACHED + AT)), (written, 0x0000_0400), "{op:#x}");
        // Valid again, the line is still dirty.
        cpu.dma(AT, 1);
        cpu.set_tag(CACHED + AT, 0x0000_04C0);
        assert_eq!(cpu.lw(CACHED + AT), 5, "{op:#x}");
        cpu.cache(HIT_WRITE_BACK, CACHED + AT);
        assert_eq!(cpu.ram(AT), 5, "{op:#x}");
    }
}

#[test]
fn index_write_back_invalidate_takes_the_page_of_its_operand_if_the_line_was_valid() {
    let mut cpu = Machine::new();
    cpu.sw(CACHED + AT, 5);
    cpu.cache(INDEX_WRITE_BACK_INVALIDATE, UNCACHED + AT + SAME_LINE);
    assert_eq!((cpu.ram(AT), cpu.ram(AT + SAME_LINE)), (5, 0), "it is written to its own page");
    assert_eq!(cpu.tag(CACHED + AT), 0x0000_0600);
    cpu.cache(INDEX_WRITE_BACK_INVALIDATE, CACHED + AT);
    assert_eq!(cpu.tag(CACHED + AT), 0x0000_0600);
}

#[test]
fn create_dirty_exclusive_makes_room_without_a_read_and_is_clean() {
    let mut cpu = Machine::new();
    cpu.sw(CACHED + AT, 5);
    cpu.dma(AT + SAME_LINE, 8);
    cpu.cache(CREATE_DIRTY_EXCLUSIVE, CACHED + AT + SAME_LINE);
    assert_eq!(cpu.ram(AT), 5, "the old line is written back");
    assert_eq!(cpu.lw(CACHED + AT + SAME_LINE), 5, "the bytes are still the old ones");
    cpu.cache(HIT_WRITE_BACK, CACHED + AT + SAME_LINE);
    assert_eq!(cpu.ram(AT + SAME_LINE), 8, "it was clean");
    cpu.sw(CACHED + AT + SAME_LINE, 9);
    cpu.cache(CREATE_DIRTY_EXCLUSIVE, CACHED + AT + SAME_LINE);
    cpu.cache(HIT_WRITE_BACK, CACHED + AT + SAME_LINE);
    assert_eq!(cpu.ram(AT + SAME_LINE), 9, "a hit does not make a dirty line clean");
}

#[test]
fn tags_show_valid_and_page_and_never_dirty() {
    let mut cpu = Machine::new();
    for (state, valid) in [(0x00, 0), (0x40, 0), (0x80, 0xC0), (0xC0, 0xC0)] {
        cpu.set_tag(CACHED + AT, 0xF123_4500 | state | 0x3F);
        assert_eq!(cpu.tag(UNCACHED + AT), 0x0123_4500 | valid | 0xF000_0000 & 0x0FFF_FF00);
    }
    cpu.set_tag(CACHED + AT, 0);
    cpu.lw(CACHED + AT);
    let clean = cpu.tag(CACHED + AT);
    cpu.sw(CACHED + AT, 1);
    assert_eq!((clean, cpu.tag(CACHED + AT)), (0x0000_04C0, 0x0000_04C0));
}

/// The index has VA[12], the tag has PA[12]. The bytes go to the tag's page.
#[test]
fn a_page_mapped_across_bit_12_is_written_back_to_its_own_address() {
    let mut cpu = Machine::new();
    // 4 KiB pages: VA 0x0000 is PA 0x5000 and VA 0x1000 is PA 0x4000, cached and
    // writable.
    let lo = |page: u32| page << 6 | 3 << 3 | 0b111;
    cpu.ctx.tlb_entries.write(0, TlbEntryRaw {
        page_mask: 0,
        entry_hi: 0,
        entry_lo0: lo(5),
        entry_lo1: lo(4),
    });
    cpu.sw(0x1120, 0xAB);
    assert_eq!(cpu.ram(0x4120), 0);
    cpu.cache(HIT_WRITE_BACK, 0x1120);
    assert_eq!((cpu.ram(0x4120), cpu.ram(0x5120)), (0xAB, 0));
}

#[test]
fn k0_and_the_page_decide_whether_an_access_is_cached() {
    let mut cpu = Machine::new();
    let config = cpu.ctx.read_cop0(16);
    cpu.ctx.write_cop0(16, config & !7 | 2);
    cpu.sw(CACHED + AT, 3);
    assert_eq!(cpu.ram(AT), 3);
    let lo = |coherency: u32| 4 << 6 | coherency << 3 | 0b111;
    for coherency in 0..8 {
        cpu.dma(AT, 0);
        cpu.caches = PrimaryCaches::cold();
        cpu.ctx.tlb_entries.write(0, TlbEntryRaw {
            page_mask: 0,
            entry_hi: 0,
            entry_lo0: lo(coherency),
            entry_lo1: lo(coherency),
        });
        cpu.sw(0x120, 4);
        assert_eq!(cpu.ram(AT) == 4, coherency == 2, "C={coherency}");
    }
}

#[test]
#[should_panic(expected = "outside RDRAM")]
fn a_dirty_line_with_a_page_outside_rdram_stops_the_run() {
    crate::runtime::set_mi_repeat_hook(|| panic!("invalid victim consumed Repeat"));
    let mut cpu = Machine::new();
    cpu.sw(CACHED + AT, 5);
    cpu.set_tag(CACHED + AT, 0x0480_0000 >> 4 | 0xC0);
    cpu.lw(CACHED + AT);
}

#[test]
fn a_write_back_is_reported_as_one_store_of_the_whole_line() {
    thread_local! {
        static SEEN: RefCell<Vec<crate::runtime::GuestWriteEvent>> = const { RefCell::new(Vec::new()) };
    }
    let mut cpu = Machine::new();
    crate::runtime::set_write_observer(Some(|event| SEEN.with_borrow_mut(|seen| seen.push(event))));
    cpu.sw(CACHED + AT + 4, 5);
    assert!(SEEN.with_borrow(Vec::is_empty), "nothing is on the bus yet");
    cpu.lw(CACHED + AT + SAME_LINE);
    crate::runtime::set_write_observer(None);
    let seen = SEEN.take();
    assert!(
        matches!(
            seen[..],
            [crate::runtime::GuestWriteEvent::Range { physical_offset, len: 16, .. }]
                if u64::from(physical_offset) == AT
        ),
        "{seen:?}"
    );
}

#[test]
fn a_snapshot_brings_back_every_line() {
    let mut cpu = Machine::new();
    cpu.sw(CACHED + AT, 5);
    cpu.cache(HIT_INVALIDATE, CACHED + AT);
    cpu.sw(CACHED + 0x40, 6);
    EXACT.set(Some(cpu.caches));
    let saved = snapshot().unwrap();
    assert!(saved.is_possible());
    select_exact(true);
    assert_ne!(snapshot().unwrap(), saved);
    restore(Some(&saved));
    assert_eq!(snapshot().unwrap(), saved);
    let mut short = saved.clone();
    short.data_words.pop();
    let mut stray = saved;
    stray.data_tags[3] |= 1 << 20;
    assert!(!short.is_possible() && !stray.is_possible());
    select_exact(false);
    assert_eq!(snapshot(), None);
}

/// Bytes in guest order, and nothing shared with the code under test.
struct ByteModel {
    ram: Vec<u8>,
    lines: Vec<ByteLine>,
}

#[derive(Clone, Default)]
struct ByteLine {
    page: usize,
    valid: bool,
    dirty: bool,
    bytes: [u8; 16],
}

impl ByteModel {
    fn push_out(&mut self, index: usize) {
        let line = &self.lines[index];
        if line.valid && line.dirty {
            let at = line.page * 4096 + index * 16 % 4096;
            self.ram[at..at + 16].copy_from_slice(&line.bytes);
        }
    }

    fn byte(&mut self, at: usize, cached: bool, store: Option<u8>) -> u8 {
        if !cached {
            if let Some(byte) = store {
                self.ram[at] = byte;
            }
            return self.ram[at];
        }
        let index = at / 16 % 512;
        if !(self.lines[index].valid && self.lines[index].page == at / 4096) {
            self.push_out(index);
            let bytes = self.ram[at & !15..][..16].try_into().unwrap();
            self.lines[index] = ByteLine { page: at / 4096, valid: true, dirty: false, bytes };
        }
        let line = &mut self.lines[index];
        if let Some(byte) = store {
            line.bytes[at % 16] = byte;
            line.dirty = true;
        }
        line.bytes[at % 16]
    }

    fn read(&mut self, at: usize, len: usize, cached: bool) -> u64 {
        (at..at + len).fold(0, |value, at| value << 8 | u64::from(self.byte(at, cached, None)))
    }

    fn write(&mut self, at: usize, bytes: &[u8], cached: bool) {
        for (nth, &byte) in bytes.iter().enumerate() {
            self.byte(at + nth, cached, Some(byte));
        }
    }

    fn cache(&mut self, op: u8, at: usize) {
        let index = at / 16 % 512;
        let hit = self.lines[index].valid && self.lines[index].page == at / 4096;
        match op {
            INDEX_WRITE_BACK_INVALIDATE if self.lines[index].valid => {
                self.push_out(index);
                self.lines[index].valid = false;
                self.lines[index].page = at / 4096;
            }
            CREATE_DIRTY_EXCLUSIVE if !hit => {
                self.push_out(index);
                self.lines[index].valid = true;
                self.lines[index].dirty = false;
                self.lines[index].page = at / 4096;
            }
            HIT_INVALIDATE if hit => self.lines[index].valid = false,
            HIT_WRITE_BACK_INVALIDATE if hit => {
                self.push_out(index);
                self.lines[index].valid = false;
            }
            HIT_WRITE_BACK if hit => {
                self.push_out(index);
                self.lines[index].dirty = false;
            }
            _ => {}
        }
    }
}

/// Every load and store at every alignment, uncached aliases, DMA and every
/// operation, over few enough lines that they push each other out.
#[test]
fn random_accesses_match_a_model_made_of_bytes() {
    const OPS: [u8; 5] = [
        INDEX_WRITE_BACK_INVALIDATE,
        CREATE_DIRTY_EXCLUSIVE,
        HIT_INVALIDATE,
        HIT_WRITE_BACK_INVALIDATE,
        HIT_WRITE_BACK,
    ];
    let mut cpu = Machine::new();
    let mut model = ByteModel { ram: vec![0; 0x2_0000], lines: vec![ByteLine::default(); 512] };
    let mut state = 0x1160_u64;
    let mut random = || {
        // splitmix64
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mixed = (state ^ state >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ mixed >> 31
    };
    for step in 0..200_000 {
        let (pick, value, old) = (random(), random(), random());
        // Four lines, in both halves of the cache and in four pages of each.
        let at = pick as usize % 64 + (pick >> 8) as usize % 2 * 0x1000 + (pick >> 10) as usize % 4 * 0x2000;
        let cached = pick >> 16 & 3 != 0;
        let base = if cached { CACHED } else { UNCACHED };
        let va = |at: usize| base + at as u64;
        let (at2, at4, at8, in4, in8) = (at & !1, at & !3, at & !7, at % 4, at % 8);
        let kind = pick >> 24 & 31;
        let word = value as u32;
        let (bytes4, bytes8) = (word.to_be_bytes(), value.to_be_bytes());
        // Loads give both sides' register. Stores give nothing.
        let (got, wanted) = cpu.bus(|ctx, bus| match kind {
            0 => (bus.try_load_w_translated(ctx, va(at4)).unwrap() as u32 as u64, model.read(at4, 4, cached)),
            1 => (bus.try_load_h_translated(ctx, va(at2)).unwrap() as u16 as u64, model.read(at2, 2, cached)),
            2 => (bus.try_load_hu_translated(ctx, va(at2)).unwrap() as u64, model.read(at2, 2, cached)),
            3 => (bus.try_load_b_translated(ctx, va(at)).unwrap() as u8 as u64, model.read(at, 1, cached)),
            4 => (bus.try_load_bu_translated(ctx, va(at)).unwrap() as u64, model.read(at, 1, cached)),
            5 => (bus.try_load_d_translated(ctx, va(at8)).unwrap(), model.read(at8, 8, cached)),
            6 => {
                let mut register = (old as u32).to_be_bytes();
                for nth in 0..4 - in4 {
                    register[nth] = model.read(at + nth, 1, cached) as u8;
                }
                let got = bus.try_load_wl_translated(ctx, old, va(at)).unwrap();
                (got as u32 as u64, u64::from(u32::from_be_bytes(register)))
            }
            7 => {
                let mut register = (old as u32).to_be_bytes();
                for nth in 0..=in4 {
                    register[3 - in4 + nth] = model.read(at4 + nth, 1, cached) as u8;
                }
                let got = bus.try_load_wr_translated(ctx, old, va(at)).unwrap();
                (got as u32 as u64, u64::from(u32::from_be_bytes(register)))
            }
            8 => {
                let mut register = old.to_be_bytes();
                for nth in 0..8 - in8 {
                    register[nth] = model.read(at + nth, 1, cached) as u8;
                }
                (bus.try_load_dl_translated(ctx, old, va(at)).unwrap(), u64::from_be_bytes(register))
            }
            9 => {
                let mut register = old.to_be_bytes();
                for nth in 0..=in8 {
                    register[7 - in8 + nth] = model.read(at8 + nth, 1, cached) as u8;
                }
                (bus.try_load_dr_translated(ctx, old, va(at)).unwrap(), u64::from_be_bytes(register))
            }
            10 | 11 => {
                bus.try_store_w_translated(ctx, va(at4), word).unwrap();
                model.write(at4, &bytes4, cached);
                (0, 0)
            }
            12 | 13 => {
                bus.try_store_h_translated(ctx, va(at2), word).unwrap();
                model.write(at2, &bytes4[2..], cached);
                (0, 0)
            }
            14 | 15 => {
                bus.try_store_b_translated(ctx, va(at), word).unwrap();
                model.write(at, &bytes4[3..], cached);
                (0, 0)
            }
            16 => {
                bus.try_store_wl_translated(ctx, va(at), u64::from(word)).unwrap();
                model.write(at, &bytes4[..4 - in4], cached);
                (0, 0)
            }
            17 => {
                bus.try_store_wr_translated(ctx, va(at), word).unwrap();
                model.write(at4, &bytes4[3 - in4..], cached);
                (0, 0)
            }
            18 => {
                bus.try_store_d_translated(ctx, va(at8), value).unwrap();
                model.write(at8, &bytes8, cached);
                (0, 0)
            }
            19 => {
                bus.try_store_dl_translated(ctx, va(at), value).unwrap();
                model.write(at, &bytes8[..8 - in8], cached);
                (0, 0)
            }
            20 => {
                bus.try_store_dr_translated(ctx, va(at), value).unwrap();
                model.write(at8, &bytes8[7 - in8..], cached);
                (0, 0)
            }
            21 => (0, 0),
            _ => {
                let op = OPS[value as usize % OPS.len()];
                bus.cache_instruction(ctx, op, va(at4), None).unwrap();
                model.cache(op, at4);
                (0, 0)
            }
        });
        assert_eq!(got, wanted, "step {step}, kind {kind} at {at:#x}");
        if kind == 21 {
            cpu.dma(at4 as u64, word);
            model.ram[at4..at4 + 4].copy_from_slice(&bytes4);
        }
        for page in 0..8 {
            for word in (page * 0x1000..page * 0x1000 + 64).step_by(4) {
                let wanted = u32::from_be_bytes(model.ram[word..word + 4].try_into().unwrap());
                assert_eq!(cpu.ram(word as u64), wanted, "step {step}, RDRAM at {word:#x}");
            }
        }
    }
}

#[test]
fn dcache_dirty_victims_and_explicit_writebacks_cost_one_transfer_each() {
    use crate::take_mmio_stall_cycles as drain;
    let mut ctx = RecompContext::new();
    let mut bytes = vec![0; 0x8000];
    let mut mem = Rdram::new(&mut bytes);
    let at = CACHED + AT;
    cpi::reset_caches();
    drain();
    mem.try_store_b_translated(&ctx, at, 7).unwrap();
    assert_eq!(drain(), 45);
    assert_eq!(mem.try_load_b_translated(&ctx, UNCACHED + AT), Ok(7));
    assert_eq!(drain(), 0, "play keeps the bytes in RDRAM");
    let dirty = cpi::dcache_tags();
    mem.try_load_d_translated(&ctx, at + SAME_LINE).unwrap();
    assert_eq!(drain(), 90, "dirty victim plus refill");
    cpi::restore_dcache_tags(&dirty);
    cpi::cache_instruction(&mut ctx, HIT_WRITE_BACK, at, None).unwrap();
    assert_eq!(drain(), 45);
    cpi::cache_instruction(&mut ctx, HIT_WRITE_BACK, at, None).unwrap();
    mem.try_load_w_translated(&ctx, at).unwrap();
    assert_eq!(drain(), 0, "the written line is clean and valid");
    mem.try_load_w_translated(&ctx, at + SAME_LINE).unwrap();
    assert_eq!(drain(), 45, "a clean victim costs no writeback");
}

#[test]
fn dcache_timing_uses_virtual_index_physical_page_and_guest_cacheability() {
    use crate::take_mmio_stall_cycles as drain;
    let mut ctx = RecompContext::new();
    ctx.initialize_invalid_tlb_entries();
    let mut bytes = vec![0; 0x8000];
    let mem = Rdram::new(&mut bytes);
    cpi::reset_caches();
    drain();
    let lo = |coherency: u32| 4 << 6 | coherency << 3 | 7;
    ctx.tlb_entries.write(0, TlbEntryRaw {
        page_mask: 0,
        entry_hi: 0,
        entry_lo0: lo(2),
        entry_lo1: lo(3),
    });
    mem.try_load_w_translated(&ctx, 0x120).unwrap();
    assert_eq!(drain(), 0, "C=2 bypasses the cache");
    mem.try_load_w_translated(&ctx, 0x1120).unwrap();
    mem.try_load_w_translated(&ctx, CACHED + AT).unwrap();
    assert_eq!(drain(), 90, "different virtual indices for the same physical line");
    cpi::cache_instruction(&mut ctx, INDEX_LOAD_TAG, 0x1120, None).unwrap();
    assert_eq!(ctx.cop0_tag_lo, 4 << 8 | 0xc0);
    let before = cpi::dcache_tags();
    assert!(mem.try_load_w_translated(&ctx, CACHED + 0x8120).is_err());
    assert!(cpi::cache_instruction(&mut ctx, HIT_INVALIDATE, 0x1122, None).is_err());
    let config = ctx.read_cop0(16);
    ctx.write_cop0(16, config & !7 | 2);
    mem.try_load_w_translated(&ctx, CACHED + AT + SAME_LINE).unwrap();
    assert_eq!(drain(), 0);
    assert_eq!(cpi::dcache_tags(), before, "faults and K0=2 leave tags untouched");
}

#[test]
fn mi_repeat_replaces_each_dirty_bus_write_for_all_lengths() {
    thread_local! {
        static LENGTH: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
        static TAKES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    crate::runtime::set_mi_repeat_hook(|| {
        TAKES.set(TAKES.get() + 1);
        LENGTH.take()
    });
    #[derive(Clone, Copy, Debug)]
    enum Transfer {
        Cache(u8),
        Load,
        Store,
    }
    use Transfer::*;
    let pattern = 0x0123_4567_89ab_cdefu64.to_be_bytes();
    const ROW: u64 = 0x4000;
    for at in [AT, ROW + 2032] {
        for length in 1..=128u8 {
            for op in [
                Cache(HIT_WRITE_BACK),
                Cache(HIT_WRITE_BACK_INVALIDATE),
                Cache(INDEX_WRITE_BACK_INVALIDATE),
                Cache(CREATE_DIRTY_EXCLUSIVE),
                Load,
                Store,
            ] {
                let mut cpu = Machine::new();
                cpu.storage.fill(0x5a);
                TAKES.set(0);
                LENGTH.set(Some(length));
                let a = CACHED + at;
                let alias = a + SAME_LINE;
                for (i, word) in [0xdead_beef, 0x8765_4321, 0x0123_4567, 0x89ab_cdef].into_iter().enumerate() {
                    cpu.sw(a + i as u64 * 4, word);
                }
                cpu.cache(HIT_WRITE_BACK, alias);
                cpu.cache(CREATE_DIRTY_EXCLUSIVE, a);
                let tag = cpu.tag(a);
                cpu.cache(HIT_INVALIDATE, a);
                cpu.cache(INDEX_WRITE_BACK_INVALIDATE, a);
                cpu.set_tag(a, tag);
                assert_eq!(TAKES.get(), 0);
                crate::take_mmio_stall_cycles();
                match op {
                    Cache(INDEX_WRITE_BACK_INVALIDATE) => {
                        cpu.cache(INDEX_WRITE_BACK_INVALIDATE, UNCACHED + at + SAME_LINE);
                    }
                    Cache(CREATE_DIRTY_EXCLUSIVE) => cpu.cache(CREATE_DIRTY_EXCLUSIVE, alias),
                    Cache(hit) => cpu.cache(hit, a + 12),
                    Store => cpu.sw(alias, 7),
                    Load => assert_eq!(cpu.lw(alias), 0x5a5a_5a5a),
                }
                let refill = match op {
                    Load | Store => cpi::DCACHE_MISS_CYCLES,
                    Cache(_) => 0,
                };
                assert_eq!(crate::take_mmio_stall_cycles(), cpi::DCACHE_WRITE_BACK_CYCLES + refill);
                assert_eq!((TAKES.get(), LENGTH.get()), (1, None));
                let mut expected = [0x5a; 2048 + 32];
                for i in 0..usize::from(length) {
                    expected[16 + ((at as usize + i) & 2047)] = pattern[i & 7];
                }
                for (i, word) in expected.chunks_exact(4).enumerate() {
                    let pa = ROW - 16 + 4 * i as u64;
                    assert_eq!(cpu.ram(pa), u32::from_be_bytes(word.try_into().unwrap()),
                        "{op:?} at {at:#x}, length {length}, PA {pa:#x}");
                }
                cpu.sw(a, 0xfedc_ba98);
                cpu.cache(HIT_WRITE_BACK, a);
                assert_eq!(cpu.ram(at), 0xfedc_ba98);
            }
        }
    }
    crate::take_mmio_stall_cycles();
}

#[test]
fn mi_repeat_observes_only_the_written_bytes_across_a_row_boundary() {
    thread_local! {
        static SEEN: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    }
    let mut cpu = Machine::new();
    crate::runtime::set_mi_repeat_hook(|| Some(19));
    crate::runtime::set_write_observer(Some(|event| {
        if let crate::runtime::GuestWriteEvent::Range { physical_offset, len, .. } = event {
            SEEN.with_borrow_mut(|seen| seen.extend(physical_offset..physical_offset + len));
        }
    }));
    cpu.sw(CACHED + 0x47fc, 7);
    cpu.cache(HIT_WRITE_BACK, CACHED + 0x47f0);
    crate::runtime::set_write_observer(None);
    assert_eq!(SEEN.take(), (0x47f0..0x4800).chain(0x4000..0x4003).collect::<Vec<_>>());
}
