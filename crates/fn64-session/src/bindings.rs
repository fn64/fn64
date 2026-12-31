//! Host-shim bindings discovered in the boot bank, and which kernel they elect.

use fn64_abi::recompiled::{AbiHostShimBindingV1 as Binding, AbiHostShimV1 as Shim};
use fn64_discover_core::host_bindings::{
    choose_kernel_authority, discover_flash_host_bindings, discover_pi_start_dma_host_binding,
    discover_programmed_io_host_bindings, discover_stop_thread_host_binding,
    extract_flash_handle_vram, infer_cartridge_save_chip_with_header,
    probe_wm_block_runtime_host_bindings,
    stop_timer_beside_host_set_timer, CartridgeSaveInference, GuestKernelReason,
    HostBindingProbeOutcome, HostBindingSymbol, KernelAuthorityChoice, StopTimerBesideHostSetTimer,
};

/// Which kernel runs the guest's threads and queues.
pub(crate) enum KernelPlan {
    /// The cartridge's own libultra; every boot binding is dropped.
    Guest { reason: String, dropped: usize },
    /// Diagnostic arm: host shims over a whole discovered kernel core.
    Host { bindings: Vec<Binding> },
}

pub(crate) struct DiscoveredBindings {
    pub kernel: KernelPlan,
    pub flash_handle_vram: Option<u32>,
    pub save_inference: CartridgeSaveInference,
}

fn map_symbol(symbol: HostBindingSymbol) -> Option<Shim> {
    Some(match symbol {
        HostBindingSymbol::OsCreateMesgQueue => Shim::OsCreateMesgQueue,
        HostBindingSymbol::OsCreateThread => Shim::OsCreateThread,
        HostBindingSymbol::OsEPiStartDma => Shim::OsEPiStartDma,
        HostBindingSymbol::OsPiStartDma => Shim::OsPiStartDma,
        HostBindingSymbol::OsGetThreadPri => Shim::OsGetThreadPri,
        HostBindingSymbol::OsRecvMesg => Shim::OsRecvMesg,
        HostBindingSymbol::OsSendMesg => Shim::OsSendMesg,
        HostBindingSymbol::OsSetEventMesg => Shim::OsSetEventMesg,
        HostBindingSymbol::OsSiDeviceBusy => Shim::OsSiDeviceBusy,
        HostBindingSymbol::OsSetThreadPri => Shim::OsSetThreadPri,
        HostBindingSymbol::OsSetTimer => Shim::OsSetTimer,
        HostBindingSymbol::OsSpTaskLoad => Shim::OsSpTaskLoad,
        HostBindingSymbol::OsSpTaskStartGo => Shim::OsSpTaskStartGo,
        HostBindingSymbol::OsSpTaskYield => Shim::OsSpTaskYield,
        HostBindingSymbol::OsSpTaskYielded => Shim::OsSpTaskYielded,
        HostBindingSymbol::OsStartThread => Shim::OsStartThread,
        HostBindingSymbol::OsStopThread => Shim::OsStopThread,
        HostBindingSymbol::OsEPiWriteIo => Shim::OsEPiWriteIo,
        HostBindingSymbol::OsEPiReadIo => Shim::OsEPiReadIo,
        HostBindingSymbol::OsFlashInit => Shim::OsFlashInit,
        HostBindingSymbol::OsFlashSectorErase => Shim::OsFlashSectorErase,
        HostBindingSymbol::OsFlashReadArray => Shim::OsFlashReadArray,
        HostBindingSymbol::OsFlashReadId => Shim::OsFlashReadId,
        HostBindingSymbol::OsFlashReadStatus => Shim::OsFlashReadStatus,
        HostBindingSymbol::OsFlashClearStatus => Shim::OsFlashClearStatus,
        HostBindingSymbol::OsFlashAllErase => Shim::OsFlashAllErase,
        HostBindingSymbol::OsFlashWriteBuffer => Shim::OsFlashWriteBuffer,
        HostBindingSymbol::OsFlashWriteArray => Shim::OsFlashWriteArray,
        HostBindingSymbol::OsStopTimer => Shim::OsStopTimer,
        HostBindingSymbol::OsDriveRomInit => return None,
    })
}

pub(crate) fn discover_bindings(
    rom_header: &[u8],
    boot_words: &[u32],
    va_start: u32,
    host_kernel: bool,
) -> DiscoveredBindings {
    let probed = probe_wm_block_runtime_host_bindings(boot_words, va_start);
    let mut bindings: Vec<Binding> = Vec::new();
    for (sym, outcome) in &probed {
        if let HostBindingProbeOutcome::Resolved { vram } = outcome {
            if let Some(shim) = map_symbol(*sym) {
                bindings.push(Binding {
                    target_pc: *vram,
                    shim,
                });
            }
        }
    }
    if let Ok(Some(stop)) = discover_stop_thread_host_binding(boot_words, va_start) {
        bindings.push(Binding {
            target_pc: stop.vram,
            shim: Shim::OsStopThread,
        });
    }
    // Without a host `osSetTimer` the guest's own timer pair stays consistent.
    let mut timer_family_fallback = None;
    if bindings.iter().any(|b| b.shim == Shim::OsSetTimer) {
        match stop_timer_beside_host_set_timer(boot_words, va_start) {
            StopTimerBesideHostSetTimer::Bind(stop) => bindings.push(Binding {
                target_pc: stop.vram,
                shim: Shim::OsStopTimer,
            }),
            StopTimerBesideHostSetTimer::Absent => {}
            StopTimerBesideHostSetTimer::GuestKernel(error) => timer_family_fallback = Some(error),
        }
    }
    if let Ok(Some(pi)) = discover_pi_start_dma_host_binding(boot_words, va_start) {
        bindings.push(Binding {
            target_pc: pi.vram,
            shim: Shim::OsPiStartDma,
        });
    }
    let pio = discover_programmed_io_host_bindings(boot_words, va_start);
    for b in &pio {
        if let Some(shim) = map_symbol(b.symbol) {
            bindings.push(Binding {
                target_pc: b.vram,
                shim,
            });
        }
    }
    let flash = discover_flash_host_bindings(boot_words, va_start, &pio);
    let mut flash_handle_vram: Option<u32> = None;
    for b in &flash {
        if let Some(shim) = map_symbol(b.symbol) {
            bindings.push(Binding {
                target_pc: b.vram,
                shim,
            });
            if b.symbol == HostBindingSymbol::OsFlashInit {
                flash_handle_vram = extract_flash_handle_vram(boot_words, va_start, b.vram);
            }
        }
    }
    let authority = if !host_kernel {
        None
    } else {
        Some(choose_kernel_authority(
            probed.iter().filter_map(|(symbol, outcome)| {
                matches!(outcome, HostBindingProbeOutcome::Resolved { .. }).then_some(*symbol)
            }),
            timer_family_fallback,
        ))
    };
    let guest_kernel_reason = match authority {
        Some(KernelAuthorityChoice::HostKernel) => None,
        None => Some("default".to_owned()),
        Some(KernelAuthorityChoice::GuestKernel(GuestKernelReason::NoKernelBindings)) => {
            Some("0 kernel bindings".to_owned())
        }
        Some(KernelAuthorityChoice::GuestKernel(GuestKernelReason::PartialKernel {
            unbound,
            ..
        })) => Some(format!("partial kernel: {unbound:?} unbound")),
        Some(KernelAuthorityChoice::GuestKernel(GuestKernelReason::AmbiguousStopTimer(error))) => {
            Some(format!(
                "timer family fallback: osStopTimer {error:?} beside a host osSetTimer"
            ))
        }
    };
    let kernel = match guest_kernel_reason {
        Some(reason) => KernelPlan::Guest {
            reason,
            dropped: bindings.len(),
        },
        None => KernelPlan::Host { bindings },
    };
    let save_inference =
        infer_cartridge_save_chip_with_header(rom_header, boot_words, va_start, &flash);
    DiscoveredBindings {
        kernel,
        flash_handle_vram,
        save_inference,
    }
}
