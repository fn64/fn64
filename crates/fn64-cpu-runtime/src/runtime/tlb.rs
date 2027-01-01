//! The TLB of one CPU context, and the instruction pages it translated last.

use super::TlbEntryRaw;
use std::cell::Cell;
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};

pub const TLB_ENTRIES: usize = 32;

static NEXT_TLB_STATE_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_tlb_state_id() -> u64 {
    NEXT_TLB_STATE_ID.fetch_add(1, Ordering::Relaxed)
}

/// How many instruction pages are remembered.
const FETCH_PAGES: usize = 4;
/// No TLB page is smaller, so one translation holds for all of these bytes.
const PAGE_BYTES: u32 = 4096;

/// The 32 raw entries. Reading them goes through [`Deref`]. There is no
/// `DerefMut`, so every change goes through [`Tlb::write`] or [`Tlb::replace`],
/// which forget the pages that the old entries translated and advance the
/// globally unique `state_id`.
#[derive(Clone, Debug)]
pub struct Tlb {
    entries: [TlbEntryRaw; TLB_ENTRIES],
    fetch_pages: FetchPages,
    state_id: u64,
}

impl Default for Tlb {
    fn default() -> Self {
        Self {
            entries: [TlbEntryRaw::default(); TLB_ENTRIES],
            fetch_pages: FetchPages::default(),
            state_id: next_tlb_state_id(),
        }
    }
}

impl Tlb {
    /// Globally unique identifier for this exact 32-entry TLB table state.
    /// Advances on every [`Tlb::write`] or [`Tlb::replace`] that alters an
    /// entry, and is distinct across independently constructed `Tlb` instances.
    #[inline]
    pub fn state_id(&self) -> u64 {
        self.state_id
    }

    /// Change one entry.
    pub fn write(&mut self, index: usize, entry: TlbEntryRaw) {
        if self.entries[index] != entry {
            self.entries[index] = entry;
            self.fetch_pages = FetchPages::default();
            self.state_id = next_tlb_state_id();
        }
    }

    /// Take over the entries of another thread, a snapshot or a capture.
    pub fn replace(&mut self, entries: [TlbEntryRaw; TLB_ENTRIES]) {
        if self.entries != entries {
            self.entries = entries;
            self.fetch_pages = FetchPages::default();
            self.state_id = next_tlb_state_id();
        }
    }

    /// The physical address of an instruction, if its page is remembered.
    #[inline]
    pub(super) fn remembered_fetch(&self, address: FetchAddress) -> Option<u32> {
        let tag = address.tag();
        let pages = &self.fetch_pages.pages;
        let page = pages.iter().map(Cell::get).find(|page| page.tag == tag)?;
        Some(page.physical | address.va % PAGE_BYTES)
    }

    /// Remember what a scan of the current entries gave for `address`.
    pub(super) fn remember_fetch(&self, address: FetchAddress, physical: u32) {
        let FetchPages { pages, next } = &self.fetch_pages;
        pages[usize::from(next.get())].set(FetchPage {
            tag: address.tag(),
            physical: physical & !(PAGE_BYTES - 1),
        });
        next.set((next.get() + 1) % FETCH_PAGES as u8);
    }
}

impl From<[TlbEntryRaw; TLB_ENTRIES]> for Tlb {
    fn from(entries: [TlbEntryRaw; TLB_ENTRIES]) -> Self {
        Self {
            entries,
            fetch_pages: FetchPages::default(),
            state_id: next_tlb_state_id(),
        }
    }
}

impl Deref for Tlb {
    type Target = [TlbEntryRaw; TLB_ENTRIES];

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

/// An instruction in KUSEG, fetched in 32-bit kernel mode with ERL clear. Its
/// translation depends on nothing but this and the TLB entries.
#[derive(Clone, Copy, Debug)]
pub(super) struct FetchAddress {
    va: u32,
    asid: u8,
}

impl FetchAddress {
    /// `None` for any other address or mode.
    #[inline]
    pub(super) fn new(vaddr: u64, status: u32, entry_hi: u64) -> Option<Self> {
        const STATUS_ERL: u32 = 1 << 2;
        const STATUS_KSU_MASK: u32 = 0b11 << 3;
        const STATUS_KX: u32 = 1 << 7;
        (vaddr < 0x8000_0000 && status & (STATUS_ERL | STATUS_KSU_MASK | STATUS_KX) == 0).then_some(
            Self {
                va: vaddr as u32,
                asid: entry_hi as u8,
            },
        )
    }

    /// The page and the ASID. Never zero, which marks an empty slot.
    #[inline]
    fn tag(self) -> u32 {
        const USED: u32 = 1 << 8;
        self.va & !(PAGE_BYTES - 1) | USED | u32::from(self.asid)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FetchPage {
    tag: u32,
    physical: u32,
}

#[derive(Clone, Debug, Default)]
struct FetchPages {
    pages: [Cell<FetchPage>; FETCH_PAGES],
    /// The slot to fill next.
    next: Cell<u8>,
}

/// Each slot is set as a whole.
impl std::panic::RefUnwindSafe for FetchPages {}

#[cfg(test)]
mod tests {
    use super::super::{
        DataAccessError, DataAccessKind, InstructionTranslationDiagnosticErrorV1, RecompContext,
        TranslatedDataAddress,
    };
    use super::*;

    const GLOBAL: u32 = 1;
    const VALID: u32 = 1 << 1;
    const ERL: u32 = 1 << 2;
    const SUPERVISOR: u32 = 0b01 << 3;
    const USER: u32 = 0b10 << 3;
    const UX: u32 = 1 << 5;
    const SX: u32 = 1 << 6;
    const KX: u32 = 1 << 7;
    const VA: u32 = 0x0040_0040;

    /// A pair of 4 KiB pages.
    fn pair(va: u32, asid: u8, physical: [u32; 2], flags: u32) -> TlbEntryRaw {
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: crate::GuestPc::new(va).sign_extended() & 0xc000_00ff_ffff_e000
                | u64::from(asid),
            entry_lo0: physical[0] >> 6 | flags,
            entry_lo1: physical[1] >> 6 | flags,
        }
    }

    /// `VA` is mapped to 0x10_0040 for ASID 0.
    fn mapped() -> RecompContext {
        let mut ctx = RecompContext::new();
        ctx.initialize_invalid_tlb_entries();
        let entry = pair(VA, 0, [0x10_0000, 0x30_0000], VALID);
        ctx.tlb_entries.write(3, entry);
        ctx
    }

    fn remembered(ctx: &RecompContext, va: u32) -> bool {
        FetchAddress::new(u64::from(va), ctx.cop0_status, ctx.cop0_entry_hi)
            .and_then(|address| ctx.tlb_entries.remembered_fetch(address))
            .is_some()
    }

    fn remembered_pages(ctx: &RecompContext) -> usize {
        let pages = &ctx.tlb_entries.fetch_pages.pages;
        pages.iter().filter(|page| page.get().tag != 0).count()
    }

    /// The fetch, which has to agree with a scan. `None` for a fault or a trap.
    fn fetch(ctx: &RecompContext, va: u32) -> Option<u32> {
        let vaddr = crate::GuestPc::new(va).sign_extended();
        let scan = ctx.translate_data_address_diagnostic(vaddr, DataAccessKind::Load);
        let fetched = ctx.translate_instruction_address_diagnostic_v1(va);
        match (scan, fetched) {
            (Ok(scan), Ok(fetched)) => {
                let physical = match scan {
                    TranslatedDataAddress::Direct(address) => address as u32 & 0x1fff_ffff,
                    TranslatedDataAddress::DirectPhysical(physical)
                    | TranslatedDataAddress::Mapped(physical) => physical,
                };
                assert_eq!(fetched.get(), physical, "fetch from {va:#x}");
                Some(physical)
            }
            (Err(scan), Err(fetched)) => {
                assert_eq!(fetched, scan, "fetch from {va:#x}");
                None
            }
            (scan, fetched) => panic!("fetch from {va:#x}: {fetched:?}, a scan {scan:?}"),
        }
    }

    /// Fetch from a remembered page, change the context, and fetch again.
    #[track_caller]
    fn after(change: impl FnOnce(&mut RecompContext)) -> Option<u32> {
        let mut ctx = mapped();
        assert_eq!(fetch(&ctx, VA), Some(0x10_0040));
        assert!(remembered(&ctx, VA));
        change(&mut ctx);
        fetch(&ctx, VA)
    }

    fn stage(ctx: &mut RecompContext, entry: TlbEntryRaw) {
        ctx.cop0_page_mask = entry.page_mask;
        ctx.cop0_entry_hi = entry.entry_hi;
        ctx.cop0_entry_lo0 = entry.entry_lo0;
        ctx.cop0_entry_lo1 = entry.entry_lo1;
    }

    #[test]
    fn a_page_is_remembered_for_all_of_its_words_and_for_no_other() {
        let ctx = mapped();
        // An empty slot does not pass for page 0 of ASID 0.
        assert_eq!((fetch(&ctx, 0), remembered_pages(&ctx)), (None, 0));
        assert_eq!(fetch(&ctx, VA), Some(0x10_0040));
        assert!(remembered(&ctx, VA & !0xfff) && remembered(&ctx, VA | 0xfff));
        assert!(!remembered(&ctx, VA + 0x1000));
        assert_eq!(fetch(&ctx, VA & !0xfff | 0xffc), Some(0x10_0ffc));
        assert_eq!(fetch(&ctx, VA + 0x1000), Some(0x30_0040));
        assert_eq!(fetch(&ctx, VA), Some(0x10_0040));
        assert_eq!(remembered_pages(&ctx), 2);
        // The execution lane shares the pages.
        let translated = ctx.translate_instruction_address(u64::from(VA)).unwrap();
        assert_eq!(translated.get(), 0x10_0040);
        assert_eq!(remembered_pages(&ctx), 2);
    }

    #[test]
    fn tlb_writes_move_a_remembered_page() {
        let moved = pair(VA, 0, [0x20_0000, 0x30_0000], VALID);
        let to = Some(0x20_0040);
        assert_eq!(after(|ctx| ctx.tlb_entries.write(3, moved)), to);
        let tlbwi = |ctx: &mut RecompContext| {
            stage(ctx, moved);
            ctx.cop0_index = 3;
            ctx.tlbwi_record();
        };
        assert_eq!(after(tlbwi), to);
        let tlbwr = |ctx: &mut RecompContext| {
            ctx.advance_cop0_random(28);
            assert_eq!(ctx.cop0_random(), 3);
            stage(ctx, moved);
            ctx.tlbwr_record();
        };
        assert_eq!(after(tlbwr), to);
        assert_eq!(after(RecompContext::initialize_invalid_tlb_entries), None);
        // What another thread, a save or a capture brings along.
        let import = |ctx: &mut RecompContext| {
            let mut entries = *ctx.tlb_entries;
            entries[3] = moved;
            ctx.tlb_entries.replace(entries);
        };
        assert_eq!(after(import), to);
        let restore = |ctx: &mut RecompContext| {
            let mut snapshot = ctx.evidence_snapshot_v1();
            snapshot.tlb_entries[3] = moved;
            ctx.restore_evidence_snapshot_v1(&snapshot);
        };
        assert_eq!(after(restore), to);
    }

    #[test]
    fn a_change_to_any_entry_can_end_a_translation() {
        let invalid = pair(VA, 0, [0x10_0000, 0x30_0000], 0);
        assert_eq!(after(|ctx| ctx.tlb_entries.write(3, invalid)), None);
        // A second match and a malformed mask are undefined, in any slot.
        let second = pair(VA, 0, [0x10_0000, 0x30_0000], VALID);
        assert_eq!(after(|ctx| ctx.tlb_entries.write(9, second)), None);
        let malformed = |ctx: &mut RecompContext| {
            let mut entry = ctx.tlb_entries[20];
            entry.page_mask = 0x2000;
            ctx.tlb_entries.write(20, entry);
        };
        assert_eq!(after(malformed), None);
    }

    #[test]
    fn a_random_write_beside_a_remembered_page_can_make_a_second_match() {
        let second = |ctx: &mut RecompContext| {
            ctx.write_cop0(6, 31); // Wired
            assert_eq!(ctx.cop0_random(), 31);
            stage(ctx, pair(VA, 0, [0x20_0000, 0x30_0000], VALID));
            ctx.tlbwr_record();
            assert!(matches!(
                ctx.translate_instruction_address_diagnostic_v1(VA),
                Err(
                    InstructionTranslationDiagnosticErrorV1::MultipleTlbMatches {
                        first_index: 3,
                        second_index: 31,
                        ..
                    }
                )
            ));
        };
        assert_eq!(after(second), None);
    }

    #[test]
    fn the_same_entries_keep_the_remembered_pages() {
        let ctx = &mut mapped();
        fetch(ctx, VA);
        ctx.tlb_entries.write(3, ctx.tlb_entries[3]);
        ctx.tlb_entries.replace(*ctx.tlb_entries);
        assert!(remembered(ctx, VA));
        // A staged register changes no entry.
        ctx.cop0_page_mask = 0x6000;
        ctx.cop0_entry_lo0 = 0;
        assert!(remembered(ctx, VA));
        assert!(remembered(&ctx.clone(), VA));
    }

    #[test]
    fn the_asid_is_read_live() {
        let other = pair(VA, 7, [0x20_0000, 0x30_0000], VALID);
        let ctx = &mut mapped();
        ctx.tlb_entries.write(5, other);
        assert_eq!(fetch(ctx, VA), Some(0x10_0040));
        ctx.write_cop0(10, 7);
        assert_eq!(fetch(ctx, VA), Some(0x20_0040));
        ctx.write_cop0_64(10, 8);
        assert_eq!(fetch(ctx, VA), None);
        ctx.cop0_index = 3;
        ctx.tlbr_read();
        assert_eq!(fetch(ctx, VA), Some(0x10_0040));
        // A global page alone, and next to a page of one ASID.
        let global = pair(VA, 0, [0x10_0000, 0x30_0000], VALID | GLOBAL);
        ctx.tlb_entries.write(3, global);
        for (asid, expected) in [(1, Some(0x10_0040)), (7, None), (1, Some(0x10_0040))] {
            ctx.cop0_entry_hi = asid;
            assert_eq!(fetch(ctx, VA), expected, "ASID {asid}");
        }
    }

    #[test]
    fn every_bit_of_the_asid_counts() {
        for bit in 0..8 {
            let other = |ctx: &mut RecompContext| ctx.cop0_entry_hi = 1 << bit;
            assert_eq!(after(other), None, "ASID bit {bit}");
        }
    }

    #[test]
    fn the_upper_bits_of_an_entry_count_in_every_mode() {
        for upper in [1 << 32, 1 << 39, 1 << 62, 1 << 63] {
            let mut ctx = mapped();
            let mut entry = ctx.tlb_entries[3];
            entry.entry_hi |= upper;
            ctx.tlb_entries.write(3, entry);
            for status in [0, SUPERVISOR, USER, KX, SUPERVISOR | SX, USER | UX] {
                ctx.cop0_status = status;
                assert_eq!(fetch(&ctx, VA), None, "{upper:#x}, Status {status:#x}");
            }
        }
    }

    #[test]
    fn only_32_bit_kernel_fetches_from_kuseg_are_remembered() {
        assert_eq!(after(|ctx| ctx.cop0_status = ERL), Some(VA), "direct");
        assert_eq!(after(|ctx| ctx.cop0_status = USER), Some(0x10_0040));
        for status in [ERL, SUPERVISOR, USER, KX] {
            let mut ctx = mapped();
            ctx.cop0_status = status;
            assert!(fetch(&ctx, VA).is_some());
            assert_eq!(remembered_pages(&ctx), 0, "Status {status:#x}");
        }
        let mut ctx = mapped();
        let high = pair(0xc040_0000, 0, [0x20_0000, 0x30_0000], VALID);
        ctx.tlb_entries.write(9, high);
        assert_eq!(fetch(&ctx, 0xc040_0040), Some(0x20_0040));
        assert_eq!(fetch(&ctx, 0x8000_0040), Some(0x40));
        assert_eq!(remembered_pages(&ctx), 0);
    }

    #[test]
    fn a_large_page_keeps_its_middle_address_bits() {
        let mut ctx = mapped();
        let mut entry = pair(0x0080_0000, 0, [0x20_0000, 0x40_0000], VALID);
        entry.page_mask = 0x6000;
        ctx.tlb_entries.write(9, entry);
        for _ in 0..2 {
            assert_eq!(fetch(&ctx, 0x0080_3120), Some(0x20_3120));
            assert_eq!(fetch(&ctx, 0x0080_7120), Some(0x40_3120));
        }
        assert!(remembered(&ctx, 0x0080_3000) && !remembered(&ctx, 0x0080_2000));
    }

    #[test]
    fn a_physical_address_keeps_all_of_its_32_bits() {
        let mut ctx = mapped();
        let entry = pair(VA, 0, [0xf123_4000, 0x30_0000], VALID);
        ctx.tlb_entries.write(3, entry);
        for _ in 0..2 {
            assert_eq!(fetch(&ctx, VA), Some(0xf123_4040));
        }
        assert!(remembered(&ctx, VA));
    }

    /// A fetched page is not a permission to store to it.
    #[test]
    fn data_accesses_do_not_use_the_remembered_pages() {
        let ctx = mapped();
        fetch(&ctx, VA);
        let store = ctx.translate_data_address(u64::from(VA), DataAccessKind::Store);
        assert!(matches!(store, Err(DataAccessError::Tlb(_))));
    }

    /// Few pages and ASIDs, so that entries often match and often clash.
    #[test]
    fn any_order_of_changes_agrees_with_a_scan() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut below = |bound: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 16) as u32 % bound
        };
        let (mut hits, mut scans, mut faults) = (0, 0, 0);
        let mut ctx = mapped();
        for _ in 0..200_000 {
            match below(40) {
                0..=2 => {
                    let flags = below(8) | if below(4) == 0 { 0 } else { VALID };
                    let physical = [below(0x800) << 12, below(0x800) << 12];
                    let mut entry = pair(below(6) << 13, below(3) as u8, physical, flags);
                    entry.page_mask = [0, 0, 0, 0x6000, 0x1_e000][below(5) as usize];
                    entry.page_mask |= u32::from(below(400) == 0) << 13;
                    entry.entry_hi |= u64::from(below(20) == 0) << 32;
                    ctx.tlb_entries.write(below(3) as usize, entry);
                }
                3 => ctx.tlb_entries.replace(*mapped().tlb_entries),
                4 | 5 => ctx.cop0_entry_hi = u64::from(below(3)),
                6 => ctx.cop0_status = [0, 0, 0, 2, KX, ERL, USER][below(7) as usize],
                _ => {
                    let va = below(12) << 12 | below(0x400) << 2;
                    let va = if below(20) == 0 { va | 1 << 31 } else { va };
                    let hit = remembered(&ctx, va);
                    let fault = fetch(&ctx, va).is_none();
                    assert!(!(hit && fault));
                    hits += u32::from(hit);
                    faults += u32::from(fault);
                    scans += u32::from(!hit && !fault);
                }
            }
        }
        assert!(
            hits > 5_000 && scans > 5_000 && faults > 5_000,
            "{hits} {scans} {faults}"
        );
    }
}
