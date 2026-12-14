//! The host memory-protection and fault-delivery surface the write barrier needs.
//!
//! Everything platform-specific about the barrier lives here, behind five
//! operations: [`page_size`], [`map_anonymous`]/[`unmap`], [`mprotect`], and
//! [`install_fault_handler`]. The barrier's own logic (spans, dirty set,
//! promotion) is platform-neutral and reaches the host only through these.
//!
//! Unix delivers a write to a read-only page as `SIGSEGV` (Linux, Darwin) or
//! `SIGBUS` (Darwin); Windows delivers an `EXCEPTION_ACCESS_VIOLATION` to a
//! vectored exception handler. Both call [`super::handle_fault`] with the
//! faulting address and resume the store when it returns `true`.

/// Page may be read.
pub(super) const PROT_READ: i32 = 0x1;
/// Page may be written.
pub(super) const PROT_WRITE: i32 = 0x2;

#[cfg(unix)]
pub(super) use unix::*;
#[cfg(windows)]
pub(super) use windows::*;

#[cfg(not(any(unix, windows)))]
compile_error!("fn64-abi's write barrier supports Unix and Windows hosts only");

#[cfg(unix)]
mod unix {
    use super::{PROT_READ, PROT_WRITE};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The previously installed handlers, so a fault we do not own is forwarded
    /// to whatever would have received it -- ordinarily the Rust runtime's,
    /// which prints a segfault diagnosis. Swallowing an unrelated SIGSEGV would
    /// turn a crash with a message into a silent infinite loop.
    static PREVIOUS_SEGV: AtomicUsize = AtomicUsize::new(0);
    static PREVIOUS_BUS: AtomicUsize = AtomicUsize::new(0);

    const SA_FLAGS: libc::c_int = libc::SA_SIGINFO | libc::SA_ONSTACK;

    pub(in crate::write_barrier) fn page_size() -> usize {
        // SAFETY: no pointers, no state.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        assert!(size > 0, "sysconf(_SC_PAGESIZE) failed");
        size as usize
    }

    /// A fresh zero-filled anonymous read-write mapping of `len` bytes.
    pub(in crate::write_barrier) fn map_anonymous(len: usize) -> Option<*mut u8> {
        // SAFETY: a fresh anonymous private mapping; no fixed address, no file.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                PROT_READ | PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        (base != libc::MAP_FAILED).then(|| base.cast())
    }

    /// # Safety
    ///
    /// `base`/`len` must be exactly a mapping returned by [`map_anonymous`].
    pub(in crate::write_barrier) unsafe fn unmap(base: *mut u8, len: usize) {
        libc::munmap(base.cast(), len);
    }

    /// Set the protection of `[addr, addr + len)`; returns 0 on success.
    ///
    /// # Safety
    ///
    /// `addr` must be page-aligned and the range inside a mapping this process
    /// owns.
    pub(in crate::write_barrier) unsafe fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32 {
        libc::mprotect(addr.cast(), len, prot)
    }

    unsafe fn fault_address(info: *mut libc::siginfo_t) -> usize {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            (*info).si_addr() as usize
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            (*info).si_addr as usize
        }
    }

    /// The write-fault handler.
    ///
    /// ASYNC-SIGNAL-SAFE BY CONSTRUCTION: it reads and writes atomics and calls
    /// `mprotect`. No allocation, no `RefCell`, no lock, no formatting. It runs
    /// on the guest store path with the runtime's state arbitrarily borrowed.
    extern "C" fn fault_handler(
        signal: libc::c_int,
        info: *mut libc::siginfo_t,
        _context: *mut libc::c_void,
    ) {
        // SAFETY: the kernel hands a valid `siginfo_t` with `SA_SIGINFO`.
        if !info.is_null() && super::super::handle_fault(unsafe { fault_address(info) }) {
            return;
        }
        // Not ours. Restore whatever was installed before and let it run, so an
        // ordinary segfault still produces its ordinary diagnosis rather than
        // spinning here forever on a fault we will never clear. Reinstalling
        // rather than calling: the previous handler may be `SIG_DFL`, which is
        // not a callable address. Returning re-executes the faulting
        // instruction, which faults again into the restored handler.
        let slot = match signal {
            libc::SIGBUS => &PREVIOUS_BUS,
            _ => &PREVIOUS_SEGV,
        };
        // SAFETY: an all-zero `sigaction` is a valid starting value.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = slot.load(Ordering::Relaxed);
        action.sa_flags = SA_FLAGS;
        // SAFETY: a valid action and no old-action out-pointer.
        unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) };
    }

    /// Install the fault handler for `SIGSEGV` and `SIGBUS`; whether it took.
    pub(in crate::write_barrier) fn install_fault_handler() -> bool {
        // SAFETY: an all-zero `sigaction` is a valid starting value.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = fault_handler as *const () as usize;
        // `SA_ONSTACK` so a fault taken on a nearly-exhausted coroutine stack
        // still has somewhere to run. `corosensei` stacks are 8 MiB and the
        // handler uses a few words, but the flag costs nothing and its absence
        // is the failure mode with no diagnosis.
        action.sa_flags = SA_FLAGS;
        // SAFETY: `sa_mask` is a valid out-pointer.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        for (signal, slot) in [
            (libc::SIGSEGV, &PREVIOUS_SEGV),
            (libc::SIGBUS, &PREVIOUS_BUS),
        ] {
            // SAFETY: an all-zero `sigaction` is a valid out-value.
            let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: valid action and out-pointer.
            if unsafe { libc::sigaction(signal, &action, &mut previous) } != 0 {
                return false;
            }
            slot.store(previous.sa_sigaction, Ordering::Relaxed);
        }
        true
    }
}

#[cfg(windows)]
mod windows {
    use super::PROT_WRITE;
    use windows_sys::Win32::System::{
        Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS},
        Memory::{
            VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
            PAGE_READONLY, PAGE_READWRITE,
        },
        SystemInformation::{GetSystemInfo, SYSTEM_INFO},
    };

    /// `EXCEPTION_ACCESS_VIOLATION` (NTSTATUS `0xC0000005`).
    const ACCESS_VIOLATION: i32 = 0xC000_0005_u32 as i32;
    /// `ExceptionInformation[0]` value for a write fault.
    const ACCESS_VIOLATION_WRITE: usize = 1;
    const CONTINUE_EXECUTION: i32 = -1;
    const CONTINUE_SEARCH: i32 = 0;

    pub(in crate::write_barrier) fn page_size() -> usize {
        // SAFETY: `GetSystemInfo` fully initializes the out-structure.
        let info = unsafe {
            let mut info = std::mem::MaybeUninit::<SYSTEM_INFO>::uninit();
            GetSystemInfo(info.as_mut_ptr());
            info.assume_init()
        };
        info.dwPageSize as usize
    }

    /// A fresh zero-filled committed read-write allocation of `len` bytes.
    pub(in crate::write_barrier) fn map_anonymous(len: usize) -> Option<*mut u8> {
        // SAFETY: no fixed address; the system picks one.
        let base = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        (!base.is_null()).then(|| base.cast())
    }

    /// # Safety
    ///
    /// `base` must be exactly a base returned by [`map_anonymous`]; `_len` is
    /// unused because `MEM_RELEASE` frees the whole reservation.
    pub(in crate::write_barrier) unsafe fn unmap(base: *mut u8, _len: usize) {
        VirtualFree(base.cast(), 0, MEM_RELEASE);
    }

    /// Set the protection of `[addr, addr + len)`; returns 0 on success.
    ///
    /// # Safety
    ///
    /// `addr` must be page-aligned and the range inside one allocation this
    /// process owns.
    pub(in crate::write_barrier) unsafe fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32 {
        let protection = if prot & PROT_WRITE != 0 {
            PAGE_READWRITE
        } else {
            PAGE_READONLY
        };
        let mut previous = 0u32;
        if VirtualProtect(addr.cast(), len, protection, &mut previous) != 0 {
            0
        } else {
            -1
        }
    }

    /// The write-fault handler, as a first-chance vectored exception handler.
    ///
    /// Same discipline as the Unix handler: atomics and one `VirtualProtect`,
    /// nothing that allocates or locks. Anything that is not a write access
    /// violation the barrier owns continues the search, so the Rust runtime's
    /// own handlers (stack overflow) and the OS's default still see it.
    unsafe extern "system" fn fault_handler(pointers: *mut EXCEPTION_POINTERS) -> i32 {
        let record = (*pointers).ExceptionRecord;
        if record.is_null()
            || (*record).ExceptionCode != ACCESS_VIOLATION
            || (*record).NumberParameters < 2
            || (*record).ExceptionInformation[0] != ACCESS_VIOLATION_WRITE
        {
            return CONTINUE_SEARCH;
        }
        if super::super::handle_fault((*record).ExceptionInformation[1]) {
            CONTINUE_EXECUTION
        } else {
            CONTINUE_SEARCH
        }
    }

    /// Register the vectored handler ahead of any other; whether it took.
    pub(in crate::write_barrier) fn install_fault_handler() -> bool {
        // SAFETY: `fault_handler` has the `PVECTORED_EXCEPTION_HANDLER` ABI.
        !unsafe { AddVectoredExceptionHandler(1, Some(fault_handler)) }.is_null()
    }
}
