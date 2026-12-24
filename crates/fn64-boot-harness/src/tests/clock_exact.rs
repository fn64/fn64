//! #1087 step 4: the host runs an idle guest thread instead of jumping to the
//! next device event.
use super::*;
use fn64_abi::recompiled::{
    boot_thread0_catalog_program_with_dynamic_mapped_v1, CatalogResolverInstallV1,
};
use fn64_cpu_runtime::RecompContext as RsContext;
use fn64_cpu_runtime::{
    BankId, BlockExit, BlockProgram, BlockRun, BootCicIdentity, BootContext, BootCop0Context,
    BootRegion, BootTvStandard, CatalogBlockProgramV1, CodeBank, ExecutionKey, GeneratedBankRunner,
    GuestPc, HostFunctionCatalogV1, InstructionBudget, ProgramArtifactIdentity, Rdram,
    Sha256Digest, BOOT_CONTEXT_SCHEMA_V1,
};
use fn64_runtime::{RdramAddr, RdramView, RdramViewMut};
use sha2::Digest;
use std::sync::{Mutex, MutexGuard, PoisonError};

const BANK: BankId = BankId::new(0x1087);
const PC: GuestPc = GuestPc::new(0x8000_2000);
/// Cycles per slice of the idle loop.
const SLICE: u32 = 64;
/// Count steps every second cycle.
const COMPARE: u32 = 500;
const DUE: u64 = 2 * COMPARE as u64;
/// IP7: the timer line in Cause.
const IP7: u32 = 1 << 15;
/// Where the guest stores the Count it read when it first saw the timer line.
/// Off the write-protected page of [`IDLE`].
const SEEN: u32 = 0x10_0000;
const IDLE: [u32; 9] = [
    0x4008_6800, // mfc0  t0, Cause
    0x3108_8000, // andi  t0, t0, IP7
    0x1100_fffd, // beq   t0, zero, IDLE
    0,
    0x4009_4800, // mfc0  t1, Count
    0x3c0a_8010, // lui   t2, 0x8010
    0xad49_0000, // sw    t1, 0(t2)
    0x1000_ffff, // b     .
    0,
];

/// [`IDLE`] for the block clock. The exact clock runs the words themselves.
fn idle(
    at: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    if fn64_cpu_runtime::cpi::issue_timing() {
        return BlockRun::new(BlockExit::Checkpoint(at), 0);
    }
    if ctx.read_cop0(13) & IP7 != 0 && mem.physical_rdram_word(SEEN) == Some(0) {
        mem.store_w(0xffff_ffff_8000_0000 | u64::from(SEEN), ctx.read_cop0(9));
    }
    BlockRun::new(BlockExit::Yield(at), budget.get())
}

/// The one booted program of this process.
///
/// The RDRAM write barrier's fault handler knows one allocation per process,
/// but `cargo test` gives each test its own thread and RDRAM. Without the lock:
/// test A protects its code page, test B binds its own RDRAM, then A stores to
/// that page and the handler rejects the fault (`SIGBUS`). libtest's threads
/// cannot be ordered from here, so repeated parallel runs are the check.
struct Session {
    _one_program: MutexGuard<'static, ()>,
}

impl Session {
    fn begin() -> Self {
        static ONE_PROGRAM: Mutex<()> = Mutex::new(());
        Self {
            _one_program: ONE_PROGRAM.lock().unwrap_or_else(PoisonError::into_inner),
        }
    }
}

impl Drop for Session {
    /// Runs before the field unlocks, so the next test finds no armed barrier.
    fn drop(&mut self) {
        let _ = fn64_abi::teardown_and_reset_session();
        fn64_cpu_runtime::cpi::set_issue_timing(None);
    }
}

/// Boot the idle loop at `OS_PRIORITY_IDLE`. The only device event is the VI
/// edge, hundreds of thousands of cycles away.
fn boot_idle_thread() -> Session {
    let session = Session::begin();
    fn64_abi::load_rom(vec![0; 0x100]);
    configure_test_vi();
    install_boundary_render_backend();
    let mut blocks = BlockProgram::new();
    blocks
        .register(
            CodeBank::new(BANK, PC, IDLE.to_vec()).unwrap(),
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
    // SAFETY: the allocation is leaked, and no guest runs yet.
    let mut memory =
        RdramViewMut::from_storage(unsafe { std::slice::from_raw_parts_mut(rdram, len) });
    for (at, word) in (0x2000..).step_by(4).zip(IDLE) {
        memory.write_u32(RdramAddr::from_offset(at), word);
    }
    memory.write_u32(RdramAddr::from_offset(SEEN), 0);
    // SAFETY: the allocation is leaked, so it outlives the guest thread.
    unsafe {
        boot_thread0_catalog_program_with_dynamic_mapped_v1(
            rdram, len, install, context, 0x1087, 0,
        );
    }
    session
}

/// The Count the guest stored, once it has seen the timer line.
fn seen() -> Option<u32> {
    let (rdram, len) = boundary_rdram();
    // SAFETY: the allocation is leaked, and the guest runs only in a host step.
    let memory = RdramView::from_storage(unsafe { std::slice::from_raw_parts(rdram, len) });
    Some(memory.read_u32(RdramAddr::from_offset(SEEN))).filter(|&count| count != 0)
}

/// Pump until the guest has seen Compare, for at most one field; returns the
/// cycle at which it did.
fn compare_seen_at() -> u64 {
    let vi = fn64_abi::next_vi_deadline().expect("VI configured");
    assert!(vi > 100 * DUE);
    let pump = field_replay::pump_to_vi(&mut GuestDrain::default(), None, |step| {
        assert!(step < 100_000, "the pump never reached the VI edge");
        seen().is_some()
    });
    if let Some(pump) = pump {
        assert_eq!(pump.delta_vi, 1);
    }
    // The edge itself wakes the thread that slept through Compare.
    loop {
        match seen() {
            Some(count) => return 2 * u64::from(count),
            None => assert!(fn64_abi::run_one_step()),
        }
    }
}

#[test]
fn s4_an_idle_thread_sees_compare_before_the_next_device_event() {
    let _session = boot_idle_thread();
    fn64_cpu_runtime::cpi::set_issue_timing(Some(fn64_cpu_runtime::cpi::TransferPolicy::Carry));
    let seen = compare_seen_at();
    assert!(
        (DUE..DUE + u64::from(SLICE)).contains(&seen),
        "Compare is due at {DUE}, the guest saw it at {seen}"
    );
}

#[test]
fn control_the_block_clock_still_jumps_over_an_idle_thread() {
    let _session = boot_idle_thread();
    fn64_cpu_runtime::cpi::set_issue_timing(None);
    let seen = compare_seen_at();
    assert!(seen > 100 * DUE, "the guest saw Compare at {seen}");
}
