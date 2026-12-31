//! Opt-in attribution of guest writes into chosen physical RDRAM ranges.
//!
//! Guest stores reach [`super::Rdram`] without a PC, so a watched CPU store is
//! held back until the runner's next instruction boundary, which knows which
//! instruction just retired. The hold rides on the boundary cell every runner
//! already drains, so an unwatched run executes no additional check, and the
//! bit is masked out before a runner sees it, so a watched run takes the same
//! exits as an unwatched one.

use super::WriterChannel;
use crate::execution::GuestPc;
use std::cell::{Cell, RefCell};

/// Physical `[0, 0x200)`: the four 0x80-byte VR4300 general vectors at BEV=0
/// (User's Manual section 6.4) and the 0x80 bytes after the last one.
pub const EXCEPTION_VECTOR_REGION_BYTES: u32 = 0x200;

/// What is known about the instruction behind one watched CPU store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreSite {
    Exact(GuestPc),
    /// A generated runner's control transfer only reports where it goes next;
    /// the store was in that transfer's delay slot.
    DelaySlotBefore(GuestPc),
    /// The store retired at a boundary that names no instruction.
    Unattributed,
    /// Host code stored through the guest accessors outside translated code.
    HostHelper,
}

/// One committed write that overlaps a watched range. Offset and length are
/// the writer's own, not clipped to the range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchedWrite {
    pub channel: WriterChannel,
    pub physical_offset: u32,
    pub len: u32,
    /// `Some` for [`WriterChannel::CpuInstructionStore`] only.
    pub store_site: Option<StoreSite>,
}

/// Host callbacks of an armed watch.
#[derive(Clone, Copy)]
pub struct WriteWatchHooks {
    pub in_translated_code: fn() -> bool,
    /// Runs as soon as a watched CPU store of `(physical offset, length)` has
    /// committed, with the storage it went through. That borrow is exclusive,
    /// so this is the one place that may read it: `observe` comes at the next
    /// instruction boundary, or never if this returns `false` because the
    /// storage is not the watched one.
    pub stored: fn(&[u8], u32, u32) -> bool,
    /// Runs after the bytes commit, and for a CPU store after `stored`.
    pub observe: fn(WatchedWrite),
}

thread_local! {
    static HOOKS: Cell<Option<WriteWatchHooks>> = const { Cell::new(None) };
    static RANGES: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
    static HELD_STORE: Cell<Option<(u32, u32)>> = const { Cell::new(None) };
    static PRE_STORE_HOOK: Cell<Option<fn(&mut [u8], u32, u32)>> = const { Cell::new(None) };
    static PRE_STORE_RANGES: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
}

fn coalesce_pre_store_ranges(ranges: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut coalesced: Vec<(u32, u32)> = Vec::with_capacity(ranges.len().min(64));
    for &(start, end) in ranges {
        if start >= end {
            continue;
        }
        if let Some(last) = coalesced.last_mut() {
            if start <= last.1 && end >= last.0 {
                last.0 = last.0.min(start);
                last.1 = last.1.max(end);
                continue;
            }
        }
        coalesced.push((start, end));
    }
    if coalesced.len() <= 1 {
        return coalesced;
    }
    coalesced.sort_unstable();
    let mut write = 0usize;
    for read in 1..coalesced.len() {
        let (start, end) = coalesced[read];
        if start <= coalesced[write].1 {
            coalesced[write].1 = coalesced[write].1.max(end);
        } else {
            write += 1;
            coalesced[write] = (start, end);
        }
    }
    coalesced.truncate(write + 1);
    coalesced
}

/// Install (or, with `None`, clear) the current thread's pre-store coherence
/// hook over physical `(start, end)` ranges.
///
/// When a guest CPU store targets an overlapping physical range, the hook runs
/// BEFORE the CPU bytes are written, receiving the active mutable RDRAM slice
/// so host subsystems (such as an in-flight async RDP batch) can materialize
/// pending writes into RDRAM without aliasing UB or clobbering the CPU store.
/// Uses `try_with` so Drop/teardown during TLS destruction never panics.
pub fn set_pre_store_watch(ranges: &[(u32, u32)], hook: Option<fn(&mut [u8], u32, u32)>) {
    let coalesced = if hook.is_some() {
        coalesce_pre_store_ranges(ranges)
    } else {
        Vec::new()
    };
    let (lo, hi) = match (coalesced.first(), coalesced.last()) {
        (Some(&(lo, _)), Some(&(_, hi))) => (lo, hi),
        _ => (u32::MAX, 0),
    };
    let active = hook.is_some() && lo < hi;
    let effective_hook = active.then_some(hook).flatten();
    if PRE_STORE_HOOK.try_with(|slot| slot.set(None)).is_err() {
        return;
    }
    super::host::set_pre_store_watch_state(lo, hi, &coalesced);
    let _ = PRE_STORE_RANGES.try_with(|watched| {
        if active {
            *watched.borrow_mut() = coalesced;
        } else {
            watched.borrow_mut().clear();
        }
    });
    let _ = PRE_STORE_HOOK.try_with(|slot| slot.set(effective_hook));
}

fn pre_store_watched(physical_offset: u32, len: u32) -> bool {
    let write_end = physical_offset.saturating_add(len);
    PRE_STORE_RANGES
        .try_with(|ranges| {
            let ranges = ranges.borrow();
            // PRE_STORE_RANGES is maintained as sorted disjoint non-empty intervals.
            let idx = ranges.partition_point(|&(_, end)| end <= physical_offset);
            ranges
                .get(idx)
                .is_some_and(|&(start, _)| start < write_end)
        })
        .unwrap_or(false)
}

#[cold]
#[inline(never)]
pub(super) fn pre_cpu_store(storage: &mut [u8], physical_offset: u32, len: u32) {
    if !pre_store_watched(physical_offset, len) {
        return;
    }
    let Some(hook) = PRE_STORE_HOOK.try_with(Cell::get).ok().flatten() else {
        return;
    };
    hook(storage, physical_offset, len);
}

/// Install (or, with `None`, clear) the current thread's watch over physical
/// `(start, end)` ranges, dropping any held store.
pub fn set_write_watch(ranges: &[(u32, u32)], hooks: Option<WriteWatchHooks>) {
    let replaced = HOOKS.with(|slot| slot.replace(None));
    RANGES.with(|watched| *watched.borrow_mut() = ranges.to_vec());
    HELD_STORE.with(|held| held.set(None));
    super::host::clear_watched_store_boundary();
    if replaced.is_some() != hooks.is_some() {
        super::host::count_watching_thread(hooks.is_some());
    }
    HOOKS.with(|slot| slot.set(hooks));
}

fn watched(physical_offset: u32, len: u32) -> bool {
    let write_end = physical_offset.saturating_add(len);
    RANGES.with(|ranges| {
        ranges
            .borrow()
            .iter()
            .any(|&(start, end)| physical_offset < end && start < write_end)
    })
}

#[cold]
#[inline(never)]
pub(super) fn cpu_store(storage: &[u8], physical_offset: u32, len: u32) {
    if !watched(physical_offset, len) {
        return;
    }
    let Some(hooks) = HOOKS.with(Cell::get) else {
        return;
    };
    release_held_store(StoreSite::Unattributed);
    if !(hooks.stored)(storage, physical_offset, len) {
        return;
    }
    if (hooks.in_translated_code)() {
        HELD_STORE.with(|held| held.set(Some((physical_offset, len))));
        super::host::request_watched_store_boundary();
    } else {
        observe_store(hooks, physical_offset, len, StoreSite::HostHelper);
    }
}

#[cold]
#[inline(never)]
pub(super) fn release_held_store(site: StoreSite) {
    if let Some((physical_offset, len)) = HELD_STORE.with(Cell::take) {
        if let Some(hooks) = HOOKS.with(Cell::get) {
            observe_store(hooks, physical_offset, len, site);
        }
    }
}

fn observe_store(hooks: WriteWatchHooks, physical_offset: u32, len: u32, site: StoreSite) {
    (hooks.observe)(WatchedWrite {
        channel: WriterChannel::CpuInstructionStore,
        physical_offset,
        len,
        store_site: Some(site),
    });
}

/// A write from any channel but the CPU's, which [`cpu_store`] reports.
#[cold]
#[inline(never)]
pub(super) fn external_write(channel: WriterChannel, physical_offset: u32, len: u32) {
    if !watched(physical_offset, len) {
        return;
    }
    if let Some(hooks) = HOOKS.with(Cell::get) {
        (hooks.observe)(WatchedWrite {
            channel,
            physical_offset,
            len,
            store_site: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        finalize_executable_write_exit, post_straight_instruction_exit, BankId, BlockExit,
        ExecutionKey, InstructionBudget, Rdram, RDRAM_VBASE,
    };
    const VECTORS: &[(u32, u32)] = &[(0, EXCEPTION_VECTOR_REGION_BYTES)];
    const BANK: BankId = BankId::new(7);
    const PC: u32 = 0x8000_1000;

    thread_local! {
        static SEEN: RefCell<Vec<WatchedWrite>> = const { RefCell::new(Vec::new()) };
    }

    const HOOKS_IN_GUEST: WriteWatchHooks = WriteWatchHooks {
        in_translated_code: || true,
        stored: |_, _, _| true,
        observe: |write| SEEN.with(|seen| seen.borrow_mut().push(write)),
    };

    #[cfg(feature = "dev-interpreter")]
    fn run(words: &[u32], base: u64) -> crate::BlockRun {
        use crate::{run_bank, CodeBank, CodeCatalog, RecompContext};

        let mut catalog = CodeCatalog::new();
        catalog
            .register(CodeBank::new(BANK, GuestPc::new(PC), words.to_vec()).unwrap())
            .unwrap();
        let mut bytes = vec![0u8; 0x2000];
        let mut ctx = RecompContext::new();
        ctx.set_r(4, base);
        run_bank(
            &catalog,
            BANK,
            ExecutionKey::new(BANK, GuestPc::new(PC)),
            InstructionBudget::new(words.len() as u32).unwrap(),
            &mut ctx,
            &mut Rdram::new(&mut bytes),
        )
        .unwrap()
    }

    fn sites() -> Vec<StoreSite> {
        SEEN.with(|seen| {
            seen.take()
                .into_iter()
                .map(|write| write.store_site.unwrap())
                .collect()
        })
    }

    #[cfg(feature = "dev-interpreter")]
    #[test]
    fn a_watched_store_names_its_pc_and_leaves_every_exit_alone() {
        const SW_R5_4_R4: u32 = 0xac85_0004;
        const BEQ_R0_R0_2: u32 = 0x1000_0002;

        let general_vector = RDRAM_VBASE | 0x180;
        for (words, store_pc) in [
            (&[0, SW_R5_4_R4, 0][..], PC + 4),
            (&[0, 0, SW_R5_4_R4][..], PC + 8),
            (&[BEQ_R0_R0_2, SW_R5_4_R4, 0][..], PC + 4),
        ] {
            set_write_watch(&[], None);
            let unwatched = run(words, general_vector);
            assert!(sites().is_empty());
            set_write_watch(VECTORS, Some(HOOKS_IN_GUEST));
            assert_eq!(run(words, general_vector), unwatched);
            assert_eq!(sites(), [StoreSite::Exact(GuestPc::new(store_pc))]);
            run(words, RDRAM_VBASE | 0x1fc);
            assert!(sites().is_empty(), "0x200 is outside the region");
        }
        set_write_watch(&[], None);
    }

    #[test]
    fn generated_runner_boundaries_release_the_held_store() {
        set_write_watch(VECTORS, Some(HOOKS_IN_GUEST));
        let mut bytes = vec![0u8; 0x400];
        let mut mem = Rdram::new(&mut bytes);
        let next = GuestPc::new(PC + 4);
        let budget = InstructionBudget::new(8).unwrap();

        mem.store_w(RDRAM_VBASE | 0x184, 1);
        assert_eq!(
            post_straight_instruction_exit(BANK, next, 1, budget, true),
            None
        );
        assert_eq!(sites(), [StoreSite::Exact(GuestPc::new(PC))]);

        mem.store_b(RDRAM_VBASE | 0x187, 1);
        let exit = BlockExit::Transfer(ExecutionKey::new(BANK, next));
        assert_eq!(finalize_executable_write_exit(BANK, exit), exit);
        assert_eq!(sites(), [StoreSite::DelaySlotBefore(next)]);
        set_write_watch(&[], None);
    }

    #[test]
    fn external_channels_report_without_a_store_site() {
        super::super::notify_pi_dma_write(0x180, 8);
        set_write_watch(VECTORS, Some(HOOKS_IN_GUEST));
        super::super::notify_pi_dma_write(0x180, 8);
        super::super::notify_sp_dma_write(0x200, 8);
        let seen = SEEN.with(RefCell::take);
        set_write_watch(&[], None);
        assert_eq!(
            seen,
            [WatchedWrite {
                channel: WriterChannel::PiDma,
                physical_offset: 0x180,
                len: 8,
                store_site: None,
            }]
        );
    }

    #[test]
    fn a_range_above_zero_sees_every_overlapping_write_and_no_other() {
        set_write_watch(&[(0x1000, 0x1200)], Some(HOOKS_IN_GUEST));
        let mut bytes = vec![0u8; 0x2000];
        let mut mem = Rdram::new(&mut bytes);
        for at in [0xffc, 0x1000, 0x11fc, 0x1200] {
            mem.store_w(RDRAM_VBASE | at, 1);
        }
        // Held stores release the one before them; this boundary the last.
        crate::runtime::take_post_instruction_boundaries();
        super::super::notify_pi_dma_write(0, 0x1000);
        super::super::notify_pi_dma_write(0x800, 0x1000);
        super::super::notify_sp_dma_write(0x11f8, 0x10);
        super::super::notify_rdp_renderer_write(0x1200, 0x10);
        let seen = SEEN.with(RefCell::take);
        set_write_watch(&[], None);
        assert_eq!(
            seen.iter()
                .map(|write| (write.channel, write.physical_offset, write.len))
                .collect::<Vec<_>>(),
            [
                (WriterChannel::CpuInstructionStore, 0x1000, 4),
                (WriterChannel::CpuInstructionStore, 0x11fc, 4),
                (WriterChannel::PiDma, 0x800, 0x1000),
                (WriterChannel::SpDma, 0x11f8, 0x10),
            ]
        );
    }

    /// The oracle is memory itself: every stored byte differs from what it
    /// replaces, so the bytes that changed are the bytes written.
    #[test]
    fn a_merge_store_reports_exactly_the_bytes_it_writes() {
        type Store = fn(&mut Rdram<'_>, u64);
        const VALUE: u64 = 0x1112_1314_1516_1718;
        let stores: [(Store, u64); 4] = [
            (|mem, at| mem.store_wl(at, VALUE as u32), 4),
            (|mem, at| mem.store_wr(at, VALUE as u32), 4),
            (|mem, at| mem.store_dl(at, VALUE), 8),
            (|mem, at| mem.store_dr(at, VALUE), 8),
        ];
        for (index, (store, width)) in stores.into_iter().enumerate() {
            for misalign in 0..width {
                set_write_watch(&[(0x1000, 0x1010)], Some(HOOKS_IN_GUEST));
                let mut bytes = vec![0u8; 0x2000];
                let mut mem = Rdram::new(&mut bytes);
                store(&mut mem, RDRAM_VBASE | (0x1000 + misalign));
                crate::runtime::take_post_instruction_boundaries();
                let changed: Vec<u32> = (0x1000..0x1010)
                    .filter(|&at| mem.load_bu(RDRAM_VBASE | u64::from(at)) != 0)
                    .collect();
                let seen: Vec<(u32, u32)> = SEEN.with(|seen| {
                    let seen = seen.take().into_iter();
                    seen.map(|write| (write.physical_offset, write.len)).collect()
                });
                assert_eq!(
                    seen,
                    [(changed[0], changed.len() as u32)],
                    "store {index} at +{misalign} changed {changed:x?}"
                );

                // Only the bytes it leaves alone are watched.
                let untouched = if index % 2 == 0 { 0x1000 } else { 0x1000 + width as u32 - 1 };
                if changed.len() < width as usize {
                    set_write_watch(&[(untouched, untouched + 1)], Some(HOOKS_IN_GUEST));
                    store(&mut mem, RDRAM_VBASE | (0x1000 + misalign));
                    crate::runtime::take_post_instruction_boundaries();
                    assert!(sites().is_empty(), "store {index} at +{misalign}");
                }
            }
        }
        set_write_watch(&[], None);
    }

    const ALONE: &str = "WRITE_WATCH_TEST_ALONE";

    /// The bit is process-wide, so this needs a process with no other test.
    #[test]
    fn the_last_watch_to_go_restores_the_fast_path() {
        use crate::runtime::host::write_watch_armed;
        if std::env::var_os(ALONE).is_none() {
            let name = "runtime::write_watch::tests::the_last_watch_to_go_restores_the_fast_path";
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(ALONE, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.contains("1 passed"), "{output:?}");
            return;
        }
        assert!(!write_watch_armed());
        set_write_watch(&[], None);
        assert!(!write_watch_armed());
        // Arming twice counts the thread once.
        set_write_watch(VECTORS, Some(HOOKS_IN_GUEST));
        set_write_watch(VECTORS, Some(HOOKS_IN_GUEST));
        std::thread::spawn(|| {
            set_write_watch(VECTORS, Some(HOOKS_IN_GUEST));
            set_write_watch(&[], None);
        })
        .join()
        .unwrap();
        assert!(write_watch_armed(), "this thread still watches");
        let mut bytes = vec![0u8; 0x200];
        Rdram::new(&mut bytes).store_w(RDRAM_VBASE | 0x180, 1);
        crate::runtime::take_post_instruction_boundaries();
        assert_eq!(sites(), [StoreSite::Unattributed]);
        set_write_watch(&[], None);
        assert!(!write_watch_armed());
    }

    #[test]
    fn pre_store_watch_flushes_overlapping_range_before_cpu_bytes_land() {
        thread_local! {
            static CALLS: Cell<u32> = const { Cell::new(0) };
        }
        fn flush_target(storage: &mut [u8], _physical: u32, _len: u32) {
            CALLS.with(|c| c.set(c.get() + 1));
            // Simulate an RDP fill of 0x0000_00FF across [0x100, 0x110).
            for chunk in storage[0x100..0x110].chunks_exact_mut(4) {
                chunk.copy_from_slice(&0x0000_00FFu32.to_ne_bytes());
            }
            set_pre_store_watch(&[], None);
        }
        CALLS.with(|c| c.set(0));
        let mut bytes = vec![0u8; 0x200];
        set_pre_store_watch(&[(0x100, 0x110)], Some(flush_target));
        let mut mem = Rdram::new(&mut bytes);
        // Non-overlapping store must not fire the hook.
        mem.store_w(RDRAM_VBASE | 0x80, 0x1122_3344);
        assert_eq!(CALLS.with(Cell::get), 0);
        // Overlapping KSEG1 store flushes the RDP fill FIRST, then writes CPU bytes on top.
        mem.store_w(0xFFFF_FFFF_A000_0104, 0xCAFE_BABE);
        assert_eq!(CALLS.with(Cell::get), 1);
        // Second store into the same range runs with the watch already disarmed.
        mem.store_w(0xFFFF_FFFF_A000_0108, 0xDEAD_BEEF);
        assert_eq!(CALLS.with(Cell::get), 1);
        assert_eq!(mem.load_w(RDRAM_VBASE | 0x100) as u32, 0x0000_00FF);
        assert_eq!(mem.load_w(RDRAM_VBASE | 0x104) as u32, 0xCAFE_BABE);
        assert_eq!(mem.load_w(RDRAM_VBASE | 0x108) as u32, 0xDEAD_BEEF);
        assert_eq!(mem.load_w(RDRAM_VBASE | 0x10C) as u32, 0x0000_00FF);
        set_pre_store_watch(&[], None);
    }

    #[test]
    fn pre_store_watch_preserves_c_store_fast_path_and_flushes_before_merge_loads() {
        fn flush_rdp(storage: &mut [u8], _physical: u32, _len: u32) {
            for offset in (0x100..0x120).step_by(4) {
                storage[offset..offset + 4].copy_from_slice(&0x1122_3344u32.to_ne_bytes());
            }
            set_pre_store_watch(&[], None);
        }
        // Keep WATCH_FAST resolved and untouched while pre-store watch is armed.
        crate::runtime::host::watch_guest_store(&[], 0, 0, 0, "init");
        let c_store_before = crate::runtime::host::c_store_allowed();
        set_pre_store_watch(&[(0x100, 0x120)], Some(flush_rdp));
        assert_eq!(
            crate::runtime::host::c_store_allowed(),
            c_store_before,
            "pre-store watch must not disable C-turn fast stores"
        );
        assert!(
            !crate::runtime::host::write_watch_armed(),
            "pre-store watch must not arm WATCH_RANGES_BIT"
        );

        // SWL at +2 writes low two bytes (offsets +2,+3) and must preserve
        // freshly flushed RDP bytes at +0,+1 rather than stale zeroes.
        let mut bytes = vec![0u8; 0x200];
        {
            let mut mem = Rdram::new(&mut bytes);
            mem.store_wl(RDRAM_VBASE | 0x102, 0xAABB_CCDD);
            assert_eq!(mem.load_w(RDRAM_VBASE | 0x100) as u32, 0x1122_AABB);
        }

        // SWR at +1 writes high two bytes (offsets +0,+1) and must preserve
        // freshly flushed RDP bytes at +2,+3.
        bytes.fill(0);
        set_pre_store_watch(&[(0x100, 0x120)], Some(flush_rdp));
        {
            let mut mem = Rdram::new(&mut bytes);
            mem.store_wr(RDRAM_VBASE | 0x101, 0xAABB_CCDD);
            assert_eq!(mem.load_w(RDRAM_VBASE | 0x100) as u32, 0xCCDD_3344);
        }

        // SDL at +4 writes the low word (+4..+8) and must preserve freshly
        // flushed RDP bytes in the high word (+0..+4).
        bytes.fill(0);
        set_pre_store_watch(&[(0x100, 0x120)], Some(flush_rdp));
        {
            let mut mem = Rdram::new(&mut bytes);
            mem.store_dl(RDRAM_VBASE | 0x10C, 0xDEAD_BEEF_0000_0000);
            assert_eq!(mem.load_d(RDRAM_VBASE | 0x108), 0x1122_3344_DEAD_BEEF);
        }

        // SDR at +3 writes the high word (+0..+4) and must preserve freshly
        // flushed RDP bytes in the low word (+4..+8).
        bytes.fill(0);
        set_pre_store_watch(&[(0x100, 0x120)], Some(flush_rdp));
        {
            let mut mem = Rdram::new(&mut bytes);
            mem.store_dr(RDRAM_VBASE | 0x113, 0x0000_0000_CAFE_BABE);
            assert_eq!(mem.load_d(RDRAM_VBASE | 0x110), 0xCAFE_BABE_1122_3344);
        }
        set_pre_store_watch(&[], None);
    }

    #[test]
    fn pre_store_watch_coalesces_ranges_and_keeps_gap_pages_unwatched() {
        fn noop(_storage: &mut [u8], _physical: u32, _len: u32) {}
        // Simulate Z-buffer in low RDRAM and color buffer in high RDRAM, with
        // unsorted/overlapping/adjacent/empty spans and a 64-page bitmap word
        // boundary crossing (pages 60..=130).
        let raw = [
            (0x003B_2000, 0x003C_0000),
            (0x0003_C000, 0x0008_3000), // pages 60..=130 (crosses words 0, 1, 2)
            (0x0003_D000, 0x0004_0000), // contained overlap
            (0x003B_0000, 0x003B_2000), // adjacent predecessor
            (0x0020_0000, 0x0020_0000), // empty (ignored)
            (0x0020_1000, 0x0020_0000), // reversed (ignored)
        ];
        assert_eq!(
            coalesce_pre_store_ranges(&raw),
            vec![(0x0003_C000, 0x0008_3000), (0x003B_0000, 0x003C_0000)]
        );

        set_pre_store_watch(&raw, Some(noop));
        // Pages strictly inside the watched spans are set, including across 64-page word boundaries.
        assert!(!crate::runtime::host::pre_store_page_watched(59));
        for page in [60usize, 63, 64, 127, 128, 130, 0x3B0, 0x3BF] {
            assert!(
                crate::runtime::host::pre_store_page_watched(page),
                "watched page {page} must be set in bitmap"
            );
        }
        // Pages in the gap between the low and high targets stay unwatched (bit = 0).
        for page in [131usize, 192, 0x100, 0x200, 0x3AF, 0x3C0] {
            assert!(
                !crate::runtime::host::pre_store_page_watched(page),
                "gap page {page} must stay unwatched in bitmap"
            );
        }

        // Binary-search exact boundary semantics.
        assert!(!pre_store_watched(0x0003_BFFC, 4));
        assert!(pre_store_watched(0x0003_BFFE, 4));
        assert!(pre_store_watched(0x0003_C000, 1));
        assert!(pre_store_watched(0x0008_2FFF, 1));
        assert!(!pre_store_watched(0x0008_3000, 4));
        assert!(!pre_store_watched(0x0020_0000, 4));
        assert!(!pre_store_watched(0x003A_FFFC, 4));
        assert!(pre_store_watched(0x003A_FFFE, 4));
        assert!(pre_store_watched(0x003B_FFFC, 4));
        assert!(!pre_store_watched(0x003C_0000, 4));

        // Re-arming to a smaller range clears previously watched pages.
        set_pre_store_watch(&[(0x0000_2000, 0x0000_3000)], Some(noop));
        assert!(crate::runtime::host::pre_store_page_watched(2));
        for page in [60usize, 64, 128, 0x3B0] {
            assert!(
                !crate::runtime::host::pre_store_page_watched(page),
                "stale page {page} must be cleared on re-arm"
            );
        }

        // Disarming clears all pages.
        set_pre_store_watch(&[], None);
        assert!(!crate::runtime::host::pre_store_page_watched(2));
    }
}
