//! The block clock is the one in play, and #1087 must not move it. Each digest
//! covers every step of the runs below: guest time, device time, the device
//! trace, what the handler saw and how the RSP ended.
//!
//! The block-v2 digests include device deadlines and D-cache transfers
//! (simulation protocol 25). A change to the block clock on purpose needs new
//! digests and a new `SIMULATION_PROTOCOL_VERSION`, which stamps recordings and
//! peers. `TimingRevision` names the clock a native artifact was built for, and
//! changes only when the artifact does.
use super::*;
use sha2::Digest;
use std::fmt::Write;

const BUDGETS: [u32; 4] = [5, 7, 64, 4096];

fn programs() -> [Program; 7] {
    [
        program!(XMIXED, xmixed, xmixed_sparse, xmixed_fixed),
        program!(XJAL, xjal, xjal_sparse, xjal_fixed),
        program!(XDMA, xdma, xdma_sparse, xdma_fixed),
        program!(XACK, xack, xack_sparse, xack_fixed),
        program!(XCART, xcart, xcart_sparse, xcart_fixed),
        program!(XSPIN, xspin, xspin_sparse, xspin_fixed),
        program!(XSIGNAL, xsignal, xsignal_sparse, xsignal_fixed),
    ]
}

/// One run with a PI transfer due, Compare due and, for `rsp`, an RSP that
/// polls SIG0. `host` asks for the time it already has after each third step.
fn record(out: &mut String, lane: Lane, program: &Program, budget: u32, rsp: bool, host: bool) {
    let setup = Setup {
        budget,
        status: IE | IM_RCP | IM_TIMER,
        pi_latency: 900,
        stored: if rsp { SP_SET_SIG0 } else { 7 },
        clock: TimingRevision::Block,
        ..Setup::default()
    };
    let guest = Guest::boot(lane, program, &setup).expect("every lane has a runner");
    if rsp {
        waits::start_rsp_wait(900);
    }
    if program.words == code::XDMA {
        guest.aim_pi(); // its own store starts the transfer
    } else {
        guest.arm_pi();
    }
    guest.arm_compare(2_000);
    let mut step = 0;
    while crate::sim_time() < 20_000 && step < 3_000 {
        assert!(crate::run_one_step());
        step += 1;
        if host && step % 3 == 0 {
            crate::advance_virtual_time(crate::sim_time());
        }
        let device = with_host(|host| host.device_fabric.now().get());
        write!(out, "{},{device};", crate::sim_time()).unwrap();
    }
    let seen = (0..8)
        .map(|i| guest.get(RECORD + 4 * i))
        .collect::<Vec<_>>();
    let sp = (crate::pi::live_sp_status(), crate::pi::live_sp_halt_wait());
    with_host(|host| writeln!(out, "{seen:x?} {sp:x?} {:?}", host.device_fabric.trace()).unwrap());
    // Under Compare's interrupt the handler spins, so an RSP may still wait.
    crate::task_dispatch::abandon_lle_poll();
}

fn digest(lane: Lane) -> String {
    let mut out = String::new();
    for program in &programs() {
        let rsp = program.words == code::XSIGNAL;
        for budget in BUDGETS {
            for host in [false, true] {
                record(&mut out, lane, program, budget, rsp, host);
            }
        }
    }
    let digest = sha2::Sha256::digest(out.as_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn control_the_block_clock_keeps_its_traces() {
    let seen = [Lane::Dynamic, Lane::Dense, Lane::Sparse, Lane::Fixed].map(digest);
    assert_eq!(seen, ["75146eedf896b26d"; 4]);
}

/// `addiu t1,t1,1 / sw t1,-0x100(sp) / b -3 / nop`: four cycles a pass, and the
/// store keeps it from being batched as an idle loop.
const STORES: [u32; 4] = [ADDIU_T1, 0xafa9_ff00, 0x1000_fffd, 0];

/// A transfer that is in flight when a slice begins ends that slice, however
/// much of the 4,096-instruction budget is left. The guest gets its interrupt
/// and its bytes on the cycle they are due. One cycle more passes only when the
/// deadline falls between a branch and its delay slot.
#[test]
fn a_slice_ends_at_a_pending_device_deadline() {
    let program = Program { words: STORES.to_vec().leak(), at: PC, native: [None; 3] };
    for due in (500..3_500).step_by(37) {
        let setup = Setup { pi_latency: due, clock: TimingRevision::Block, ..Setup::default() };
        let guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
        warm_dcache(0x8000_3f00); // Keep the loop store at one cycle.
        guest.put(0x8000_5000, 0xffff_ffff);
        guest.arm_pi();
        let raised = || with_host(|host| host.device_fabric.interrupt_pending(InterruptSource::Pi));
        while !raised() {
            assert_eq!(guest.get(0x8000_5000), 0xffff_ffff);
            assert!(crate::run_one_step());
        }
        let split = u64::from(due % 4 == 0);
        assert_eq!(crate::sim_time() - due, split, "due at {due}");
        assert_eq!(guest.get(0x8000_5000), 0, "the ROM is zero");
        // The stub ran on cycle 0, so pass n adds to t1 on cycle 4n - 3.
        let passes = (due + split + 2) / 4;
        assert_eq!(u64::from(guest.taken().unwrap().t1), passes, "due at {due}");
    }
}

/// Runs `tail` from cycle 4,096 on, where the budget of the first slice ends,
/// against a transfer due at 4,096, 4,097 and 4,098 that clears 0x8000_5000.
/// Tells when each one was raised and what the tail stored at 0x5010 and 0x5014.
fn across_the_second_slice(tail: &[u32]) -> [(u64, u32, u32); 3] {
    // The stub runs on cycle 0. Three words and 1,023 passes of four fill 4,095
    // more, and the program is short enough to miss no instruction-cache line.
    let count = [0x240a_03ff, 0, 0, ADDIU_T1, 0xafa9_ff00, 0x152a_fffd, 0];
    let words = [&count, tail, &[0x1000_ffff, 0]].concat();
    let program = Program { words: words.leak(), at: PC, native: [None; 3] };
    [4_096, 4_097, 4_098].map(|due| {
        let setup = Setup {
            status: 0,
            pi_latency: due,
            clock: TimingRevision::Block,
            ..Setup::default()
        };
        let guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
        // Isolate the one-cycle issue boundary from data refills in the
        // counting loop, the DMA target and the tail's result stores.
        for address in [0x8000_3f00, 0x8000_5000, 0x8000_5010] {
            warm_dcache(address);
        }
        for (address, word) in [(0x8000_5000, OLD), (0x8000_5010, UNSET), (0x8000_5014, UNSET)] {
            guest.put(address, word);
        }
        guest.arm_pi();
        while !with_host(|host| host.device_fabric.interrupt_pending(InterruptSource::Pi)) {
            assert!(crate::run_one_step());
        }
        let raised = crate::sim_time();
        guest.run_to(4_110);
        (raised, guest.get(0x8000_5010), guest.get(0x8000_5014))
    })
}

const OLD: u32 = 0xffff_ffff;
const UNSET: u32 = 0x5a5a_5a5a;
const LW_T0: u32 = 0x8fa8_1000; // lw t0,0x1000(sp)
const LW_T2: u32 = 0x8faa_1000; // lw t2,0x1000(sp)
const SW_T0: u32 = 0xafa8_1010; // sw t0,0x1010(sp)
const SW_T2: u32 = 0xafaa_1014; // sw t2,0x1014(sp)

/// With one cycle left an ordinary word runs alone, so a load that issues on the
/// deadline finds the new bytes. One that issues before it finds the old ones.
#[test]
fn an_ordinary_word_does_not_carry_the_next_one_past_a_deadline() {
    let seen = across_the_second_slice(&[ADDIU_T1, LW_T0, SW_T0]);
    assert_eq!(seen, [(4_096, 0, UNSET), (4_097, 0, UNSET), (4_098, OLD, UNSET)]);
}

/// A branch takes its slot along when the deadline falls between them. That is
/// the only slice that ends a cycle late, and the word behind the slot waits.
#[test]
fn a_branch_carries_only_its_slot_past_a_deadline() {
    // The branch goes to the word behind its slot.
    let seen = across_the_second_slice(&[0x1000_0001, LW_T0, LW_T2, SW_T0, SW_T2]);
    assert_eq!(seen, [(4_096, 0, 0), (4_098, OLD, 0), (4_098, OLD, 0)]);
}

/// Every lane ends its slice on each deadline, one cycle late only inside a
/// branch and its slot. Native code refuses the pair in its own way.
#[test]
fn every_lane_ends_a_slice_at_the_deadline() {
    let programs = [
        program!(XLINE, xline, xline_sparse, xline_fixed),
        program!(XBRANCH, xbranch, xbranch_sparse, xbranch_fixed),
        program!(XJAL, xjal, xjal_sparse, xjal_fixed),
    ];
    let mut late = 0;
    for program in &programs {
        for due in 1..=24 {
            // The word that runs on the deadline, if every word takes one cycle.
            let split = walk(program, 0).iter().any(|word| word.run == due && word.taken.slot);
            let raised = [Lane::Dynamic, Lane::Dense, Lane::Sparse, Lane::Fixed].map(|lane| {
                let setup = Setup {
                    status: 0,
                    pi_latency: due,
                    clock: TimingRevision::Block,
                    ..Setup::default()
                };
                let guest = Guest::boot(lane, program, &setup).unwrap();
                guest.arm_pi();
                while !with_host(|host| host.device_fabric.interrupt_pending(InterruptSource::Pi)) {
                    assert!(crate::run_one_step());
                }
                crate::sim_time()
            });
            late += u32::from(split);
            assert_eq!(raised, [due + u64::from(split); 4], "due at {due}");
        }
    }
    assert!(late > 0, "no deadline fell inside a pair");
}

/// A raw device DMA started inside an open 4,096-instruction block-clock slice
/// (with no earlier deadline pending at slice entry) ends the slice right after
/// the triggering MMIO store so the next slice clamps to the newly scheduled
/// deadline instead of running thousands of cycles past completion.
#[test]
fn a_dma_started_inside_a_slice_ends_the_slice_and_completes_on_time() {
    let program = program!(XDMA, xdma, xdma_sparse, xdma_fixed);
    for due in [269u64, 500, 900] {
        for lane in [Lane::Dynamic, Lane::Dense, Lane::Sparse, Lane::Fixed] {
            let setup = Setup {
                budget: 4_096,
                status: IE | IM_RCP,
                pi_latency: due,
                stored: 7,
                clock: TimingRevision::Block,
                ..Setup::default()
            };
            let guest = Guest::boot(lane, &program, &setup).unwrap();
            guest.put(0x8000_5000, OLD);
            guest.aim_pi();
            assert!(crate::run_one_step());
            let deadline = with_host(|host| {
                host.device_fabric
                    .next_deadline()
                    .expect("in-slice PI DMA must schedule a completion deadline")
                    .get()
            });
            assert!(
                deadline > due,
                "{lane:?} due={due}: in-slice DMA deadline {deadline} must include store elapsed offset",
            );
            assert!(
                crate::sim_time() < deadline,
                "{lane:?} due={due}: slice ran to {} past newly scheduled DMA deadline {deadline}",
                crate::sim_time(),
            );
            assert!(
                !with_host(|host| host.device_fabric.interrupt_pending(InterruptSource::Pi)),
                "{lane:?} due={due}: DMA must not have fired yet at {}",
                crate::sim_time(),
            );
            while !with_host(|host| host.device_fabric.interrupt_pending(InterruptSource::Pi)) {
                assert!(crate::run_one_step());
            }
            assert!(
                crate::sim_time() >= deadline && crate::sim_time() <= deadline + 1,
                "{lane:?} due={due}: PI interrupt raised at {}, expected {deadline}..={}",
                crate::sim_time(),
                deadline + 1,
            );
            assert_eq!(guest.get(0x8000_5000), 0, "{lane:?}: DMA bytes must commit");
            let taken = guest.taken().expect("guest exception handler must take PI interrupt");
            assert_eq!(taken.code, 0, "{lane:?}: expected hardware interrupt (ExcCode 0)");
        }
    }
}

/// A short DMA started deep inside an open slice (`elapsed > pi_latency`) must
/// anchor its completion at `store_cycle + pi_latency` rather than backdating
/// to `slice_start + pi_latency` (which previously caused it to expire in zero
/// cycles at slice exit).
#[test]
fn in_slice_dma_anchors_deadline_at_store_cycle_and_never_completes_early() {
    let mut words = vec![0u32; 64]; // 64 NOPs before PI_WR_LEN
    words.push(0xac85_000c); // sw a1, 12(a0) -> PI_WR_LEN
    words.extend([0x1000_ffff, 0]); // b . ; nop
    let program = Program {
        words: words.leak(),
        at: PC,
        native: [None; 3],
    };
    let pi_latency = 50u64;
    let setup = Setup {
        budget: 4_096,
        status: IE | IM_RCP,
        pi_latency,
        stored: 7,
        clock: TimingRevision::Block,
        ..Setup::default()
    };
    let guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
    guest.put(0x8000_5000, OLD);
    guest.aim_pi();

    assert!(crate::run_one_step());
    assert!(
        !with_host(|host| host.device_fabric.interrupt_pending(InterruptSource::Pi)),
        "PI DMA with latency {pi_latency} started after 64 NOPs must not complete on slice exit at {}",
        crate::sim_time(),
    );
    let deadline = with_host(|host| {
        host.device_fabric
            .next_deadline()
            .expect("PI DMA deadline must remain pending after slice exit")
            .get()
    });
    assert!(
        deadline >= 64 + pi_latency,
        "expected deadline >= {}, got {deadline}",
        64 + pi_latency,
    );
    assert!(crate::sim_time() < deadline);

    while !with_host(|host| host.device_fabric.interrupt_pending(InterruptSource::Pi)) {
        assert!(crate::run_one_step());
    }
    assert!(
        crate::sim_time() >= deadline && crate::sim_time() <= deadline + 1,
        "PI interrupt raised at {}, expected {deadline}..={}",
        crate::sim_time(),
        deadline + 1,
    );
    assert_eq!(guest.get(0x8000_5000), 0);
}

/// A raw MMIO write that does not schedule an earlier device deadline (either a
/// non-trigger register write or a DMA whose completion falls after an already
/// pending earlier deadline) must not prematurely shorten the open slice.
#[test]
fn a_device_write_without_an_earlier_deadline_does_not_shorten_the_slice() {
    // `sw a1, 0(a0)` writes PI_DRAM_ADDR (non-trigger), then runs 40 NOPs and spins.
    let mut words = vec![0; 8];
    words.push(0xac85_0000);
    words.extend([0; 40]);
    words.extend([0x1000_ffff, 0]);
    let program = Program {
        words: words.leak(),
        at: PC,
        native: [None; 3],
    };
    let setup = Setup {
        budget: 4_096,
        status: 0,
        pi_latency: 5_000,
        stored: 0x5000,
        clock: TimingRevision::Block,
        ..Setup::default()
    };
    let _guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
    assert!(crate::run_one_step());
    assert!(
        crate::sim_time() >= 4_096,
        "non-trigger PI_DRAM_ADDR write must not cut a 4,096-instruction slice at {}",
        crate::sim_time(),
    );
}

/// The pure static catalog runner (`run_catalog_block_program`, without dynamic
/// execution enabled) must also end the slice on an in-slice DMA trigger and
/// clamp the follow-up slice to the newly scheduled device deadline.
#[test]
fn static_catalog_runner_ends_a_slice_on_an_in_slice_dma_and_completes_on_time() {
    let program = program!(XDMA, xdma, xdma_sparse, xdma_fixed);
    let due = 269u64;
    let _clock = super::clock_oracle::ClockGuard::capture();
    with_executor(|e| *e = fn64_runtime::Executor::new_with_kernel_authority(KernelAuthority::guest_kernel()));
    with_host(|host| *host = crate::HostState::default());
    cpi::reset_caches();
    fn64_cpu_runtime::take_mmio_stall_cycles();
    crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], due);
    crate::pi::set_mi_interrupt_mask(InterruptSource::Pi.bit());

    let ram = Box::into_raw(vec![0u8; RAM].into_boxed_slice());
    for (i, &word) in program.words.iter().enumerate() {
        let offset = ((program.at + 4 * i as u32) & 0x1fff_ffff) as usize;
        // SAFETY: `ram` is a live zeroed `RAM`-byte allocation and `offset + 4 <= RAM`.
        unsafe { ram.cast::<u8>().add(offset).cast::<u32>().write(word) };
    }
    let start = ExecutionKey::new(INSTALL_BANK, GuestPc::new(program.at));
    let mut blocks = BlockProgram::new();
    blocks
        .register(
            CodeBank::new(INSTALL_BANK, GuestPc::new(program.at), program.words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                INSTALL_BANK,
                program.native[0].expect("dense XDMA runner"),
                ProgramArtifactIdentity::new([0x87; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(blocks, start, InstructionBudget::new(4_096).unwrap()).unwrap(),
        HostFunctionCatalogV1::new(vec![]).unwrap(),
        ProgramArtifactIdentity::new([0x10; 32]),
    );
    let mut context = test_boot_context(start.pc);
    context.cp0.registers[12] = 0; // keep interrupts masked; inspect MI_INTR_PI directly
    context.gprs[4] = PI;
    context.gprs[5] = 7;
    let live = set_catalog_block_program(install, RAM);
    assert!(!live.dynamic_execution_installed());
    // SAFETY: `ram` stays allocated until after the executor is reset below.
    unsafe {
        boot_thread0_catalog_live_v1(ram.cast(), RAM, live, start, context, THREAD, 10);
    }
    select_clock(TimingRevision::Block);
    with_executor(|e| e.restore_cp0_clock(0, u32::MAX, false));
    warm_icache(
        &(0..program.words.len() as u32)
            .map(|i| GuestPc::new(program.at + 4 * i))
            .collect::<Vec<_>>(),
    );
    assert!(crate::pi::write_raw_mmio_word(PI, 0x5000));
    assert!(crate::pi::write_raw_mmio_word(PI + 4, 0x1000_0000));

    assert!(crate::run_one_step());
    let deadline = with_host(|host| {
        host.device_fabric
            .next_deadline()
            .expect("static catalog in-slice PI DMA must schedule a deadline")
            .get()
    });
    assert!(
        deadline > due,
        "static catalog runner deadline {deadline} must include store elapsed offset past {due}",
    );
    assert!(
        crate::sim_time() < deadline,
        "static catalog runner must end slice after PI_WR_LEN instead of running to {} past {deadline}",
        crate::sim_time(),
    );
    while !with_host(|host| host.device_fabric.interrupt_pending(InterruptSource::Pi)) {
        assert!(crate::run_one_step());
    }
    assert!(
        crate::sim_time() >= deadline && crate::sim_time() <= deadline + 1,
        "static catalog runner raised PI interrupt at {}, expected {deadline}..={}",
        crate::sim_time(),
        deadline + 1,
    );

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    // SAFETY: executor was reset above so no coroutine holds `ram`.
    drop(unsafe { Box::from_raw(ram) });
}
