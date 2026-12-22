//! A device store inside one dispatch slice can run an RDP or RSP task that
//! rewrites already verified code through the host's raw RDRAM pointer. No
//! writer declares it, so no write token moves; the block must still be read
//! again before it runs.
#![cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]

use std::cell::Cell;

use fn64_cpu_runtime::{
    guest_write_token, set_mmio_hooks, BankId, DynamicMappedUnitCatalogV1, ExecutionKey, GuestPc,
    InstructionBudget, Rdram, RecompContext, StaticCatalogRevision,
};

const LEN: usize = 0x4000;
const VICTIM: u32 = 0x2000;
const WRITER: u32 = 0x3000;
const DEVICE_REGISTER: u64 = 0xffff_ffff_a460_0010;
const ADDIU_V0_1: u32 = 0x2402_0001;
const ADDIU_V0_99: u32 = 0x2402_0063;
const SW_ZERO_A0: u32 = 0xac80_0000;
const JR_RA: u32 = 0x03e0_0008;

thread_local! {
    static BACKING: Cell<*mut u8> = const { Cell::new(std::ptr::null_mut()) };
}

fn rewrite_victim() {
    // SAFETY: `BACKING` is the test's live `LEN`-byte buffer, and no slice of
    // it is in use while a device hook runs.
    unsafe {
        BACKING
            .get()
            .add(VICTIM as usize + 4)
            .cast::<u32>()
            .write_unaligned(ADDIU_V0_99)
    }
}

fn write_mmio(vaddr: u64, _value: u32) -> bool {
    assert_eq!(vaddr, DEVICE_REGISTER);
    rewrite_victim();
    true
}

fn read_mmio(vaddr: u64) -> Option<u32> {
    assert_eq!(vaddr, DEVICE_REGISTER);
    rewrite_victim();
    Some(0)
}

fn run_rewritten_by(device_access: u32) {
    let mut storage = vec![0u8; LEN];
    let base = storage.as_mut_ptr();
    BACKING.set(base);
    // SAFETY: `base` covers `storage`, which outlives `mem` and is not touched
    // through any other path than `BACKING`.
    let mut mem = Rdram::new(unsafe { std::slice::from_raw_parts_mut(base, LEN) });
    for (block, first) in [(VICTIM, 0), (WRITER, device_access)] {
        for (offset, word) in [first, ADDIU_V0_1, JR_RA, 0].into_iter().enumerate() {
            let vaddr = 0xffff_ffff_8000_0000 | u64::from(block + 4 * offset as u32);
            mem.store_w(vaddr, word);
        }
    }
    let mut ctx = RecompContext::new();
    ctx.set_r(4, DEVICE_REGISTER);
    let mut catalog = DynamicMappedUnitCatalogV1::new([0xa5; 32]).unwrap();
    let mut run = |block: u32| {
        let view = catalog
            .activate_and_run_basic_block_view_at_revision(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_0000 | block)),
                InstructionBudget::new(16).unwrap(),
                &mut ctx,
                &mut mem,
                StaticCatalogRevision::new(0),
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(view.run.instructions, 4);
        ctx.r_u32(2)
    };

    let previous = set_mmio_hooks(Some(read_mmio), Some(write_mmio));
    assert_eq!(run(VICTIM), 1);
    assert_eq!(run(VICTIM), 1);
    let token = guest_write_token(VICTIM, 0x1000);
    run(WRITER);
    assert_eq!(
        guest_write_token(VICTIM, 0x1000),
        token,
        "the scenario needs a write no token reports"
    );
    assert_eq!(run(VICTIM), 99);
    set_mmio_hooks(previous.0, previous.1);
}

#[test]
fn undeclared_write_from_a_device_store_is_seen() {
    run_rewritten_by(SW_ZERO_A0);
}

#[test]
fn undeclared_write_from_a_device_load_is_seen() {
    const LW_V1_A0: u32 = 0x8c83_0000;
    run_rewritten_by(LW_V1_A0);
}
