//! Opt-in attribution of guest writes into the exception-vector region.
//!
//! Guest stores reach [`super::Rdram`] without a PC, so a watched CPU store is
//! held back until the runner's next instruction boundary, which knows which
//! instruction just retired. The hold rides on the boundary cell every runner
//! already drains, so an unwatched run executes no additional check, and the
//! bit is masked out before a runner sees it, so a watched run takes the same
//! exits as an unwatched one.

use super::WriterChannel;
use crate::execution::GuestPc;
use std::cell::Cell;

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

/// One committed write that starts inside the exception-vector region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VectorRegionWrite {
    pub channel: WriterChannel,
    pub physical_offset: u32,
    pub len: u32,
    /// `Some` for [`WriterChannel::CpuInstructionStore`] only.
    pub store_site: Option<StoreSite>,
}

/// Host callbacks of an armed watch. `observe` runs after the bytes commit.
#[derive(Clone, Copy)]
pub struct VectorWatchHooks {
    pub in_translated_code: fn() -> bool,
    pub observe: fn(VectorRegionWrite),
}

thread_local! {
    static HOOKS: Cell<Option<VectorWatchHooks>> = const { Cell::new(None) };
    static HELD_STORE: Cell<Option<(u32, u32)>> = const { Cell::new(None) };
}

/// Install (or clear) the current thread's watch, dropping any held store.
pub fn set_vector_watch(hooks: Option<VectorWatchHooks>) {
    HOOKS.with(|slot| slot.set(None));
    HELD_STORE.with(|held| held.set(None));
    super::host::clear_vector_store_boundary();
    if hooks.is_some() {
        super::host::arm_vector_watch_fast_path();
    }
    HOOKS.with(|slot| slot.set(hooks));
}

#[cold]
#[inline(never)]
pub(super) fn cpu_store(physical_offset: u32, len: u32) {
    if physical_offset >= EXCEPTION_VECTOR_REGION_BYTES {
        return;
    }
    let Some(hooks) = HOOKS.with(Cell::get) else {
        return;
    };
    release_held_store(StoreSite::Unattributed);
    if (hooks.in_translated_code)() {
        HELD_STORE.with(|held| held.set(Some((physical_offset, len))));
        super::host::request_vector_store_boundary();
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

fn observe_store(hooks: VectorWatchHooks, physical_offset: u32, len: u32, site: StoreSite) {
    (hooks.observe)(VectorRegionWrite {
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
    if physical_offset >= EXCEPTION_VECTOR_REGION_BYTES {
        return;
    }
    if let Some(hooks) = HOOKS.with(Cell::get) {
        (hooks.observe)(VectorRegionWrite {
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
        finalize_executable_write_exit, post_straight_instruction_exit, run_bank, BankId,
        BlockExit, BlockRun, CodeBank, CodeCatalog, ExecutionKey, InstructionBudget, Rdram,
        RecompContext, RDRAM_VBASE,
    };
    use std::cell::RefCell;

    const BANK: BankId = BankId::new(7);
    const PC: u32 = 0x8000_1000;
    const SW_R5_4_R4: u32 = 0xac85_0004;
    const BEQ_R0_R0_2: u32 = 0x1000_0002;

    thread_local! {
        static SEEN: RefCell<Vec<VectorRegionWrite>> = const { RefCell::new(Vec::new()) };
    }

    const HOOKS_IN_GUEST: VectorWatchHooks = VectorWatchHooks {
        in_translated_code: || true,
        observe: |write| SEEN.with(|seen| seen.borrow_mut().push(write)),
    };

    fn run(words: &[u32], base: u64) -> BlockRun {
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

    #[test]
    fn a_watched_store_names_its_pc_and_leaves_every_exit_alone() {
        let general_vector = RDRAM_VBASE | 0x180;
        for (words, store_pc) in [
            (&[0, SW_R5_4_R4, 0][..], PC + 4),
            (&[0, 0, SW_R5_4_R4][..], PC + 8),
            (&[BEQ_R0_R0_2, SW_R5_4_R4, 0][..], PC + 4),
        ] {
            set_vector_watch(None);
            let unwatched = run(words, general_vector);
            assert!(sites().is_empty());
            set_vector_watch(Some(HOOKS_IN_GUEST));
            assert_eq!(run(words, general_vector), unwatched);
            assert_eq!(sites(), [StoreSite::Exact(GuestPc::new(store_pc))]);
            run(words, RDRAM_VBASE | 0x1fc);
            assert!(sites().is_empty(), "0x200 is outside the region");
        }
        set_vector_watch(None);
    }

    #[test]
    fn generated_runner_boundaries_release_the_held_store() {
        set_vector_watch(Some(HOOKS_IN_GUEST));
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
        set_vector_watch(None);
    }

    #[test]
    fn external_channels_report_without_a_store_site() {
        super::super::notify_pi_dma_write(0x180, 8);
        set_vector_watch(Some(HOOKS_IN_GUEST));
        super::super::notify_pi_dma_write(0x180, 8);
        super::super::notify_sp_dma_write(0x200, 8);
        let seen = SEEN.with(RefCell::take);
        set_vector_watch(None);
        assert_eq!(
            seen,
            [VectorRegionWrite {
                channel: WriterChannel::PiDma,
                physical_offset: 0x180,
                len: 8,
                store_site: None,
            }]
        );
    }
}
