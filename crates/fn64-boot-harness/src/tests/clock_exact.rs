//! #1087 step 4: the host runs an idle guest thread instead of jumping to the
//! next device event.
use super::*;
use fn64_abi::recompiled::{boot_thread0_catalog_program_v1, CatalogResolverInstallV1};
use fn64_cpu_runtime::RecompContext as RsContext;
use fn64_cpu_runtime::{
    BankId, BlockExit, BlockProgram, BlockRun, BootCicIdentity, BootContext, BootCop0Context,
    BootRegion, BootTvStandard, CatalogBlockProgramV1, CodeBank, ExecutionKey, GeneratedBankRunner,
    GuestPc, HostFunctionCatalogV1, InstructionBudget, ProgramArtifactIdentity, Rdram,
    Sha256Digest, BOOT_CONTEXT_SCHEMA_V1,
};
use sha2::Digest;
use std::cell::Cell;

const BANK: BankId = BankId::new(0x1087);
const PC: GuestPc = GuestPc::new(0x8000_2000);
/// Cycles per slice of the idle loop.
const SLICE: u32 = 64;
/// Count steps every second cycle.
const COMPARE: u32 = 500;
const DUE: u64 = 2 * COMPARE as u64;
/// IP7: the timer line in Cause.
const IP7: u32 = 1 << 15;

thread_local! {
    static SEEN: Cell<Option<u64>> = const { Cell::new(None) };
}

/// An idle loop. Each slice records whether the timer line is up yet.
fn idle(
    at: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RsContext,
    _: &mut Rdram<'_>,
) -> BlockRun {
    if ctx.read_cop0(13) & IP7 != 0 && SEEN.get().is_none() {
        SEEN.set(Some(2 * u64::from(ctx.read_cop0(9))));
    }
    BlockRun::new(BlockExit::Yield(at), budget.get())
}

/// Boot the idle loop at `OS_PRIORITY_IDLE`. The only device event is the VI
/// edge, hundreds of thousands of cycles away.
fn boot_idle_thread() {
    fn64_abi::load_rom(vec![0; 0x100]);
    configure_test_vi();
    install_boundary_render_backend();
    let mut blocks = BlockProgram::new();
    blocks
        .register(
            CodeBank::new(BANK, PC, vec![0; 2]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK,
                idle,
                ProgramArtifactIdentity::new([0x87; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            blocks,
            ExecutionKey::new(BANK, PC),
            InstructionBudget::new(SLICE).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0x10; 32]),
    );
    let mut cp0 = [0; 32];
    cp0[1] = 31;
    cp0[11] = u64::from(COMPARE);
    let context = BootContext {
        schema: BOOT_CONTEXT_SCHEMA_V1.to_string(),
        producer: "fn64-boot-harness idle test".to_string(),
        normalized_rom_sha256: Sha256Digest::from_bytes(sha2::Sha256::digest([0; 0x100]).into()),
        cic: BootCicIdentity {
            ipl3_sha256: Sha256Digest::from_bytes([0; 32]),
        },
        region: BootRegion {
            destination_code: b'E',
            tv_standard: BootTvStandard::Ntsc,
        },
        entry_pc: PC.get(),
        gprs: [0; 32],
        hi: 0,
        lo: 0,
        cp0: BootCop0Context { registers: cp0 },
    };
    let (rdram, len) = boundary_rdram();
    // SAFETY: the allocation is leaked, so it outlives the guest thread.
    unsafe {
        boot_thread0_catalog_program_v1(rdram, len, install, context, 0x1087, 0);
    }
}

/// Pump one field; returns the cycle at which the guest first saw Compare.
fn compare_seen_at() -> u64 {
    let vi = fn64_abi::next_vi_deadline().expect("VI configured");
    assert!(vi > 100 * DUE);
    let pump = field_replay::pump_to_vi(&mut GuestDrain::default(), None, |step| {
        assert!(step < 100_000, "the pump never reached the VI edge");
        false
    });
    assert_eq!(pump.unwrap().delta_vi, 1);
    // The edge itself wakes the thread that slept through Compare.
    while SEEN.get().is_none() {
        assert!(fn64_abi::run_one_step());
    }
    SEEN.get().unwrap()
}

#[test]
#[ignore = "#1087 step 4: the host jumps over a runnable idle thread"]
fn s4_an_idle_thread_sees_compare_before_the_next_device_event() {
    boot_idle_thread();
    fn64_cpu_runtime::cpi::set_issue_timing(Some(fn64_cpu_runtime::cpi::TransferPolicy::Carry));
    let seen = compare_seen_at();
    assert!(
        (DUE..DUE + u64::from(SLICE)).contains(&seen),
        "Compare is due at {DUE}, the guest saw it at {seen}"
    );
}

#[test]
fn control_the_block_clock_still_jumps_over_an_idle_thread() {
    boot_idle_thread();
    let seen = compare_seen_at();
    assert!(seen > 100 * DUE, "the guest saw Compare at {seen}");
}
