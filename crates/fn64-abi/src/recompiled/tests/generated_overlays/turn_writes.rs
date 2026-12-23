use super::*;
use fn64_cpu_runtime::{cpi, DynamicMappedUnitCatalogV1, VerifiedTurn};

const MMIO: u64 = 0xffff_ffff_a440_0010;
const LEN: usize = 0xa000;

thread_local! {
    static COPY: Cell<Option<(*mut u8, u32, WriterChannel)>> = const { Cell::new(None) };
}

fn read(addr: u64) -> Option<u32> {
    assert_eq!(addr as u32, MMIO as u32);
    let (base, offset, channel) = COPY.take().unwrap();
    // SAFETY: the synchronous device callback owns the live allocation until
    // the suspended load resumes. No pointer survives the callback.
    let storage = unsafe { std::slice::from_raw_parts_mut(base, LEN) };
    use fn64_cpu_runtime as cpu;
    let patch = |bytes: &mut [u8]| put_physical_word(bytes, offset, ADDIU_T1_5);
    match channel {
        WriterChannel::RdpRenderer => track_rdp_renderer_mutation(storage, patch),
        WriterChannel::RspExecutionOrHleWriteback => {
            track_rsp_execution_or_hle_mutation(storage, patch);
        }
        other => {
            patch(storage);
            let notify = match other {
                WriterChannel::CpuInstructionStore => cpu::notify_cpu_instruction_store,
                WriterChannel::PiDma => cpu::notify_pi_dma_write,
                WriterChannel::SiDma => cpu::notify_si_dma_write,
                WriterChannel::SpDma => cpu::notify_sp_dma_write,
                WriterChannel::HostAbi => cpu::notify_host_abi_write,
                WriterChannel::BootstrapOrImport => cpu::notify_bootstrap_or_import_write,
                WriterChannel::RdpRenderer | WriterChannel::RspExecutionOrHleWriteback => {
                    unreachable!()
                }
            };
            notify(offset, 4);
        }
    }
    Some(21)
}

fn copy_during_load(native: bool, delay: bool, channel: WriterChannel) {
    with_host(|host| *host = crate::HostState::default());
    let live = set_catalog_block_program(
        CatalogResolverInstallV1::new(
            install_test_program(INSTALL_BANK, 0x79),
            HostFunctionCatalogV1::new(Vec::new()).unwrap(),
            ProgramArtifactIdentity::new([0xd9; 32]),
        ),
        LEN,
    );
    let mut storage = vec![0; LEN];
    for (i, word) in IMAGE_WORDS.into_iter().enumerate() {
        put_physical_word(&mut storage, 0x9000 + 4 * i as u32, word);
    }
    let (pc, offset, remaining) = if delay {
        (LOAD_CHAIN_PC, 0x9030, 2)
    } else {
        (IMAGE_PC, 0x9004, 4)
    };
    cpi::reset_icache();
    fn64_cpu_runtime::take_mmio_stall_cycles();
    let mut mem = Rdram::new(&mut storage);
    live.reconcile_before_dispatch(&mem);
    COPY.set(Some((mem.as_mut_slice().as_mut_ptr(), offset, channel)));
    let mut ctx = RsContext::new();
    ctx.set_r(29, MMIO);
    let hooks = fn64_cpu_runtime::set_mmio_hooks(Some(read), None);
    let epoch = fn64_cpu_runtime::guest_write_epoch();
    let mut catalog = DynamicMappedUnitCatalogV1::new([1; 32]).unwrap();
    let mut run = |pc, ctx: &mut RsContext, mem: &mut Rdram<'_>| {
        catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(INSTALL_BANK, GuestPc::new(pc)),
                InstructionBudget::new(8).unwrap(),
                ctx,
                mem,
                |_| false,
                |_| false,
            )
            .unwrap()
            .run
    };
    let next = GuestPc::new(pc.get() + 4);
    let first = if native {
        emitted::run_image(
            ExecutionKey::new(IMAGE_BANK, pc),
            InstructionBudget::new(8).unwrap(),
            &mut ctx,
            &mut mem,
        )
    } else {
        run(pc.get(), &mut ctx, &mut mem)
    };
    let stalls = fn64_cpu_runtime::take_mmio_stall_cycles();
    assert_eq!(first.instructions, 1, "{channel:?}");
    assert!(
        matches!(first.exit, BlockExit::ResolveTransfer { target_pc, .. } if target_pc == next)
    );
    assert_eq!(ctx.r(9), 0);
    assert_eq!(run(next.get(), &mut ctx, &mut mem).instructions, remaining);
    assert_eq!(fn64_cpu_runtime::take_mmio_stall_cycles(), 0);
    fn64_cpu_runtime::set_mmio_hooks(hooks.0, hooks.1);
    let declared = !matches!(
        channel,
        WriterChannel::RdpRenderer | WriterChannel::RspExecutionOrHleWriteback
    );
    assert_eq!(
        fn64_cpu_runtime::guest_write_epoch(),
        epoch + u64::from(declared),
        "{channel:?}"
    );
    assert_eq!(ctx.r(8), 21);
    assert_eq!(ctx.r(9), 5);
    assert_eq!(stalls, cpi::ICACHE_MISS_CYCLES);
}

#[test]
fn dynamic_copy() {
    copy_during_load(false, false, WriterChannel::RdpRenderer);
}
#[test]
fn native_copy() {
    copy_during_load(true, false, WriterChannel::RdpRenderer);
}
#[test]
fn dynamic_delay_copy() {
    copy_during_load(false, true, WriterChannel::RdpRenderer);
}
#[test]
fn native_delay_copy() {
    copy_during_load(true, true, WriterChannel::RdpRenderer);
}

#[test]
fn worker_cannot_publish_a_renderer_copy_to_live_rdram() {
    let mut bytes = vec![0; LEN];
    // SAFETY: the registration is torn down before storage drops.
    unsafe { crate::register_process_rdram(bytes.as_mut_ptr(), LEN) };
    let rejected = std::thread::scope(|scope| {
        scope
            .spawn(|| track_rdp_renderer_mutation(&mut bytes, |storage| storage[0] = 1))
            .join()
    });
    with_host(|host| *host = crate::HostState::default());
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    let panic = rejected.unwrap_err();
    assert!(panic
        .downcast_ref::<String>()
        .is_some_and(|s| s.contains("off the emulation thread")));
    assert_eq!(bytes[0], 0);
}

#[test]
fn every_writer_channel_replaces_a_later_slot() {
    use WriterChannel::*;
    for channel in [
        CpuInstructionStore,
        PiDma,
        SiDma,
        SpDma,
        RspExecutionOrHleWriteback,
        RdpRenderer,
        HostAbi,
        BootstrapOrImport,
    ] {
        for native in [false, true] {
            copy_during_load(native, true, channel);
        }
    }
}

#[test]
fn native_declared_write_on_second_suffix_page() {
    let words = [0, 0, 0x1000_0001, ADDU_T1];
    let entry = ExecutionKey::new(INSTALL_BANK, GuestPc::new(0x8000_8ff4));
    let mut bytes = vec![0; LEN];
    let mut mem = Rdram::new(&mut bytes);
    for (i, word) in words.into_iter().enumerate() {
        mem.store_w(0xffff_ffff_8000_8ff4 + 4 * i as u64, word);
    }
    let mut turn = VerifiedTurn::begin(entry, &words, &mem).unwrap();
    mem.store_w(0xffff_ffff_a000_9000, ADDIU_T1_5);
    assert!(!turn.rest_unchanged(GuestPc::new(0x8000_8ff8), &words, 1, &mem));
}

fn reject_worker(operation: fn(&mut [u8])) {
    let mut bytes = vec![0; LEN];
    let owner = fn64_cpu_runtime::runtime::RdramOwner::register(bytes.as_ptr(), bytes.len());
    let result = std::thread::scope(|scope| scope.spawn(|| operation(&mut bytes)).join());
    drop(owner);
    assert!(result
        .unwrap_err()
        .downcast_ref::<String>()
        .is_some_and(|s| s.contains("off the emulation thread")));
}

#[test]
fn worker_cannot_open_live_rdram() {
    reject_worker(|bytes| {
        let _ = Rdram::new(bytes);
    });
}

#[test]
fn worker_cannot_start_pi_copy_to_live_rdram() {
    reject_worker(|bytes| {
        crate::load_rom_with_fixed_pi_latency(vec![0; 64], 1);
        crate::pi::start_raw_pi_dma(
            bytes.as_mut_ptr(),
            fn64_runtime::DmaDirection::ToRdram,
            fn64_runtime::RdramAddr::from_offset(0),
            fn64_runtime::PiDeviceAddress::RomOffset(0),
            8,
            "owner test",
        );
    });
}

#[test]
fn worker_cannot_advance_dma_on_live_rdram() {
    reject_worker(|bytes| {
        // A previously admitted transfer reaches its commit on the wrong thread.
        with_host(|host| {
            host.pending_pi_completions
                .push_back(crate::PendingPiCompletion {
                    request: fn64_runtime::PiDmaRequest {
                        direction: fn64_runtime::DmaDirection::ToRdram,
                        dram_addr: fn64_runtime::RdramAddr::from_offset(0),
                        device: fn64_runtime::PiDeviceAddress::RomOffset(0),
                        len: 8,
                    },
                    rdram: bytes.as_mut_ptr(),
                    rdram_len: bytes.len(),
                    owner: crate::PendingPiCompletionOwner::RawOsEvent,
                    bytes_committed: true,
                })
        });
        crate::pi::advance_device_time_step(1);
    });
}
