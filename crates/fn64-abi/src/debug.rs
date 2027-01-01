//! Development-hardware and debug-output transport shims.
//!
//! Public `rdb.h` defines the six-bit packet types and three-byte RDB packet
//! payload. Public libultra initialization/debug manuals define the MSP, KMC,
//! ISV, and RDB roles. fn64 exposes a host-selected hardware profile and an
//! owned packet log instead of probing nonexistent host MMIO or discarding
//! diagnostics.

use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DebugHardware {
    #[default]
    None,
    Msp,
    Kmc,
    Isv,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugPacket {
    pub packet_type: u8,
    pub bytes: Vec<u8>,
}

pub fn set_debug_hardware(hardware: DebugHardware) {
    with_host(|host| host.debug_hardware = hardware);
}

pub fn take_debug_packets() -> Vec<DebugPacket> {
    with_host(|host| std::mem::take(&mut host.debug_packets))
}

pub fn debug_packets_dropped() -> usize {
    with_host(|host| host.debug_packets_dropped)
}

// Host retention policy between drains, including a bound on empty packets.
const MAX_DEBUG_BYTES: usize = 1024 * 1024;
const MAX_DEBUG_PACKETS: usize = 4096;

unsafe fn collect_packet(
    shim: &'static str,
    rdram: *mut u8,
    raw: u64,
    len: usize,
    packet_type: u32,
) {
    let source = GuestSource::new(shim, raw, len);
    assert!(
        packet_type <= 63,
        "RDB packet type {packet_type} exceeds the public six-bit field"
    );
    let retain = with_host(|host| {
        let count = host.debug_packets.len();
        let used: usize = host.debug_packets.iter().map(|p| p.bytes.len()).sum();
        if count >= MAX_DEBUG_PACKETS || used.saturating_add(len) > MAX_DEBUG_BYTES {
            if host.debug_packets_dropped == 0 {
                eprintln!(
                    "[fn64-abi] {shim}: debug packet log full ({count} packets, {used} bytes retained, {len} requested; limits {MAX_DEBUG_PACKETS} packets, {MAX_DEBUG_BYTES} bytes); dropping excess packets"
                );
            }
            host.debug_packets_dropped = host.debug_packets_dropped.saturating_add(1);
            false
        } else {
            true
        }
    });
    if !retain {
        return;
    }
    let mut bytes = vec![0; len];
    // SAFETY: the ABI provides live RDRAM, with the entire source admitted
    // and no guest execution during the copy.
    unsafe { source.read_into(rdram, &mut bytes) };
    with_host(|host| {
        host.debug_packets.push(DebugPacket {
            packet_type: packet_type as u8,
            bytes,
        });
    });
}

/// `_Printf` output callback: `(void *arg, const char *str, u32 count)`.
///
/// # Safety
/// `rdram` and `ctx` must satisfy the process-lifetime recompiler ABI contract.
#[no_mangle]
pub unsafe extern "C" fn is_proutSyncPrintf_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("is_proutSyncPrintf_recomp", || {
        // SAFETY: the ABI supplies an exclusive context and live process RDRAM.
        let ctx = unsafe { &mut *ctx };
        // SAFETY: no guest code can run while copying this callback's bytes.
        unsafe {
            collect_packet(
                "is_proutSyncPrintf_recomp",
                rdram,
                ctx.r5,
                ctx.r6 as u32 as usize,
                1,
            )
        };
        ctx.r2 = ctx.r4;
    })
}

/// Internal RDB packet sender: buffer, length, and public packet type.
///
/// # Safety
/// `rdram` and `ctx` must satisfy the process-lifetime recompiler ABI contract.
#[no_mangle]
pub unsafe extern "C" fn __osRdbSend_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__osRdbSend_recomp", || {
        // SAFETY: the ABI supplies an exclusive context and live process RDRAM.
        let ctx = unsafe { &mut *ctx };
        let len = ctx.r5 as u32 as usize;
        // SAFETY: no guest code can run during the packet read.
        unsafe { collect_packet("__osRdbSend_recomp", rdram, ctx.r4, len, ctx.r6 as u32) };
        ctx.r2 = len as u64;
    })
}

fn check_hardware(ctx: *mut RecompContext, expected: DebugHardware) {
    let present = with_host(|host| host.debug_hardware == expected);
    unsafe { &mut *ctx }.r2 = u64::from(present);
}

/// Check for the host-selected MSP development-hardware profile.
///
/// # Safety
/// `ctx` must point to a live recompiler context.
#[no_mangle]
pub unsafe extern "C" fn __checkHardware_msp_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__checkHardware_msp_recomp", || {
        check_hardware(ctx, DebugHardware::Msp);
    })
}

/// Check for the host-selected KMC development-hardware profile.
///
/// # Safety
/// `ctx` must point to a live recompiler context.
#[no_mangle]
pub unsafe extern "C" fn __checkHardware_kmc_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__checkHardware_kmc_recomp", || {
        check_hardware(ctx, DebugHardware::Kmc);
    })
}

/// Check for the host-selected ISV development-hardware profile.
///
/// # Safety
/// `ctx` must point to a live recompiler context.
#[no_mangle]
pub unsafe extern "C" fn __checkHardware_isv_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__checkHardware_isv_recomp", || {
        check_hardware(ctx, DebugHardware::Isv);
    })
}

fn initialize_hardware(hardware: DebugHardware) {
    crate::system::initialize_common();
    set_debug_hardware(hardware);
}

/// Initialize common state and select MSP development hardware.
///
/// # Safety
/// The arguments must satisfy the recompiler ABI contract.
#[no_mangle]
pub unsafe extern "C" fn __osInitialize_msp_recomp(_rdram: *mut u8, _ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__osInitialize_msp_recomp", || {
        initialize_hardware(DebugHardware::Msp);
    })
}

/// Initialize common state and select KMC development hardware.
///
/// # Safety
/// The arguments must satisfy the recompiler ABI contract.
#[no_mangle]
pub unsafe extern "C" fn __osInitialize_kmc_recomp(_rdram: *mut u8, _ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__osInitialize_kmc_recomp", || {
        initialize_hardware(DebugHardware::Kmc);
    })
}

/// Initialize common state and select ISV development hardware.
///
/// # Safety
/// The arguments must satisfy the recompiler ABI contract.
#[no_mangle]
pub unsafe extern "C" fn __osInitialize_isv_recomp(_rdram: *mut u8, _ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__osInitialize_isv_recomp", || {
        initialize_hardware(DebugHardware::Isv);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ctx_zeroed;

    #[test]
    fn debug_buffers_reject_short_spans_and_drop_log_overflow() {
        for printf in [false, true] {
            let mut rdram = [0x5a; 0x84];
            with_host(|host| host.runtime_rdram_len = 0x80);
            let mut ctx = ctx_zeroed();
            ctx.r4 = 0x8000_007b;
            ctx.r5 = 5;
            ctx.r6 = 7;
            // SAFETY: five readable bytes end exactly at the active limit.
            unsafe { __osRdbSend_recomp(rdram.as_mut_ptr(), &mut ctx) };
            assert_eq!(ctx.r2, 5);
            let base = rdram.as_mut_ptr();
            crate::test_support::spawn_test_thread(1, 10, move || {
                // SAFETY: the live backing includes guard bytes past the guest limit.
                unsafe {
                    if printf {
                        ctx.r5 = ctx.r4;
                        ctx.r6 = 6;
                        is_proutSyncPrintf_recomp(base, &mut ctx);
                    } else {
                        ctx.r5 = 6;
                        __osRdbSend_recomp(base, &mut ctx);
                    }
                }
            });
            let crash = crate::try_run_one_step().expect_err("short debug span");
            assert!(crash.message.contains("exceeds RDRAM"), "{crash}");
            assert_eq!(debug_packets_dropped(), 0);
            assert_eq!(
                take_debug_packets(),
                [DebugPacket {
                    packet_type: 7,
                    bytes: vec![0x5a; 5],
                }]
            );
            assert_eq!(rdram, [0x5a; 0x84]);
            crate::teardown_and_reset_session();
        }

        let mut rdram = vec![0x7f; MAX_DEBUG_BYTES];
        with_host(|host| host.runtime_rdram_len = rdram.len());
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0000;
        ctx.r5 = MAX_DEBUG_BYTES as u64;
        // SAFETY: this live buffer fills the log exactly.
        unsafe { __osRdbSend_recomp(rdram.as_mut_ptr(), &mut ctx) };
        assert_eq!(ctx.r2, MAX_DEBUG_BYTES as u64);
        assert_eq!(debug_packets_dropped(), 0);
        ctx.r5 = 1;
        // SAFETY: the same backing is live; overflow drops instead of faulting.
        unsafe { __osRdbSend_recomp(rdram.as_mut_ptr(), &mut ctx) };
        assert_eq!(ctx.r2, 1);
        assert_eq!(debug_packets_dropped(), 1);
        let packets = take_debug_packets();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].bytes, rdram);
        crate::teardown_and_reset_session();
        assert_eq!(debug_packets_dropped(), 0);
    }

    #[test]
    fn empty_debug_packets_are_bounded_and_ignore_the_pointer() {
        let mut ctx = ctx_zeroed();
        for _ in 0..MAX_DEBUG_PACKETS {
            // SAFETY: empty packets never access guest memory.
            unsafe { __osRdbSend_recomp(std::ptr::null_mut(), &mut ctx) };
            assert_eq!(ctx.r2, 0);
        }
        assert_eq!(debug_packets_dropped(), 0);
        for _ in 0..3 {
            // SAFETY: empty packets never access guest memory; excess packets drop cleanly.
            unsafe { __osRdbSend_recomp(std::ptr::null_mut(), &mut ctx) };
            assert_eq!(ctx.r2, 0);
        }
        assert_eq!(debug_packets_dropped(), 3);
        assert_eq!(take_debug_packets().len(), MAX_DEBUG_PACKETS);
        crate::teardown_and_reset_session();
    }

    #[test]
    fn chatty_printf_survives_past_log_cap_without_drain() {
        let mut rdram = [b'x'; 0x100];
        with_host(|host| host.runtime_rdram_len = rdram.len());
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0xCAFE;
        ctx.r5 = 0x8000_0040;
        ctx.r6 = 1;
        for _ in 0..5_000 {
            // SAFETY: single byte at 0x40 is within live RDRAM.
            unsafe { is_proutSyncPrintf_recomp(rdram.as_mut_ptr(), &mut ctx) };
            assert_eq!(ctx.r2, 0xCAFE);
        }
        assert_eq!(debug_packets_dropped(), 5_000 - MAX_DEBUG_PACKETS);
        assert_eq!(take_debug_packets().len(), MAX_DEBUG_PACKETS);
        crate::teardown_and_reset_session();
        assert_eq!(debug_packets_dropped(), 0);
    }

    #[test]
    fn printf_and_rdb_preserve_exact_guest_bytes_and_packet_type() {
        let mut rdram = vec![0u8; 0x100];
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
        for (index, byte) in b"hello".iter().copied().enumerate() {
            unsafe { storage.write_u8(RdramAddr::from_offset(0x40 + index as u32), byte) };
        }
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0xCAFE;
        ctx.r5 = 0x8000_0040;
        ctx.r6 = 5;
        unsafe { is_proutSyncPrintf_recomp(rdram.as_mut_ptr(), &mut ctx) };
        assert_eq!(ctx.r2, 0xCAFE);
        assert_eq!(
            take_debug_packets(),
            vec![DebugPacket {
                packet_type: 1,
                bytes: b"hello".to_vec()
            }]
        );
    }
}
