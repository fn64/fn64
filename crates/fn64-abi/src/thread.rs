use super::*;

// ---------------------------------------------------------------------
// Thread lifecycle: osCreateThread / osStartThread / osSetThreadPri.
// Real dispatch via SectionRegistry, this wave.
// ---------------------------------------------------------------------

/// The GPR file libultra's dispatcher restores from `OSThread.context` when
/// it first runs a created thread. Public `os_thread.h` lays the context out
/// at `OSThread + 0x20` as 64-bit `at`..`t9`, `gp`, `sp`, `s8`, `ra` slots
/// (`k0`/`k1` are never saved); `osCreateThread` fills only `a0`, `sp`, `ra`,
/// and `pc`, so every other register is whatever the struct holds when the
/// thread is first dispatched. Titles rely on that: one stores its small-data
/// base into `context.gp` between `osCreateThread` and `osStartThread`, and its
/// thread faults on the first `gp`-relative store without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OsThreadDispatchGprs([u64; 32]);

impl OsThreadDispatchGprs {
    const CONTEXT_OFFSET: u32 = 0x20;
    const CONTEXT_SLOTS: [u8; 29] = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
        28, 29, 30, 31,
    ];
    const CONTEXT_END: u32 = Self::CONTEXT_OFFSET + 8 * Self::CONTEXT_SLOTS.len() as u32;

    /// `sp` and `ra` are left zero: `osCreateThread` is a host shim that never
    /// writes `context.sp`/`context.ra` into guest memory, and each dispatch
    /// lane installs its own stack and thread-exit return in their place.
    const fn host_owned(register: u8) -> bool {
        matches!(register, 29 | 31)
    }

    /// # Safety
    /// `rdram` must be the process RDRAM allocation, at least
    /// `DEFAULT_RDRAM_SIZE` bytes long.
    pub(crate) unsafe fn read(rdram: *mut u8, thread: u64) -> Self {
        let vram = thread as u32;
        let physical = vram & 0x1fff_ffff;
        let extended = thread == vram as i32 as i64 as u64 || thread == vram as u64;
        if !extended
            || !(0x8000_0000..0xc000_0000).contains(&vram)
            || physical
                .checked_add(Self::CONTEXT_END)
                .is_none_or(|end| end > fn64_runtime::rdram::DEFAULT_RDRAM_SIZE as u32)
        {
            panic!(
                "osCreateThread_recomp: OSThread pointer {thread:#018x} is not a direct-mapped \
                 KSEG0/KSEG1 RDRAM address with room for its 0x{:x}-byte saved context; first \
                 dispatch cannot restore the context libultra would",
                Self::CONTEXT_END
            );
        }
        let mut gprs = [0u64; 32];
        for (slot, &register) in Self::CONTEXT_SLOTS.iter().enumerate() {
            if Self::host_owned(register) {
                continue;
            }
            let offset = Self::CONTEXT_OFFSET + 8 * slot as u32;
            let hi = unsafe { read_stack_word(rdram, thread, offset) } as u64;
            let lo = unsafe { read_stack_word(rdram, thread, offset + 4) } as u64;
            gprs[register as usize] = (hi << 32) | lo;
        }
        Self(gprs)
    }

    pub(crate) const fn gprs(self) -> [u64; 32] {
        self.0
    }
}

/// `osCreateThread(OSThread *t, OSId id, void (*entry)(void *), void *arg,
/// void *sp, OSPri pri)` -- `a0`=t (`ctx->r4`, the `OSThread*` rdram
/// address), `a1`=id (`ctx->r5`), `a2`=entry vram (`ctx->r6`), `a3`=arg
/// (`ctx->r7`), stack-passed `sp`/`pri` at
/// `rdram[ctx.r29+0x10]`/`rdram[ctx.r29+0x14]`.
///
/// ## Correction (this wave): `t` IS needed -- a real `OSThread* -> OSId` map
///
/// A prior wave's doc comment here claimed "every real `osStartThread` call
/// site immediately follows its matching `osCreateThread` call with the
/// SAME `id` still live in a register" and treated `osStartThread_recomp`'s
/// `ctx->r4` as if it carried the `OSId` again. Real disassembly
/// (`RecompiledFuncs/funcs_0.c`, `recomp_entrypoint`'s own boot body, asm
/// 0x800004AC-0x800004B8) DISPROVES that claim: `osCreateThread`'s call
/// passes `a0=s0` (the `OSThread*` struct address, e.g. `0x80048BC0`) and
/// `a1=1` (the actual `OSId`); the immediately-following `osStartThread`
/// call passes `a0=s0` AGAIN -- the SAME `OSThread*` address, never the
/// `OSId` a second time. `fn64-abi`'s prior implementation of
/// `osStartThread_recomp` (reading `ctx->r4` as an id) would silently
/// misinterpret a real vram address as a thread id, first caught by
/// `examples/wm2000-boot`'s actual boot run (`osStartThread: no such thread
/// id 2147792064` == `0x8004_8BC0`, byte-identical to the real `OSThread*`
/// this call site passes). Fixed for real: `osCreateThread_recomp` now
/// records the `OSThread* (rdram offset) -> OSId` mapping in `HostState`
/// (`THREAD_HANDLES`, below), and every later shim keyed on "which thread"
/// via a bare `OSThread*` argument (`osStartThread_recomp`, and any future
/// one) looks it up through that map instead of assuming identity.
///
/// This wave WIRES the real dispatch: the thread's coroutine body resolves
/// `entry_vram` through `get_function` (the SAME resolution path a guest
/// `LOOKUP_FUNC` uses) and calls the resulting `RecompFunc` with the
/// process's one shared `rdram` pointer and a freshly-built `RecompContext`
/// seeded with `a0=arg` (`r4`) per o32 calling convention for a
/// single-argument thread entry point (`void entry(void *arg)`) -- matching
/// real `osCreateThread`'s documented semantics exactly ("thread entry
/// point... called with `arg` as its only argument").
///
/// # Safety
/// `ctx`/`rdram` must be valid per every other shim's contract in this file.
#[no_mangle]
pub unsafe extern "C" fn osCreateThread_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osCreateThread_recomp", || {
        let ctx = unsafe { &*ctx };
        let thread_handle = RdramAddr::from_gpr(ctx.r4);
        let requested_osid: u32 = ctx.r5 as u32;
        let entry_vram = ctx.r6 as u32;
        let arg = ctx.r7;
        let sp = read_stack_word(rdram, ctx.r29, 0x10) as u64;
        // libultra's osCreateThread stores `(s64)(s32)sp - 16` as the saved
        // `$sp`, reserving the o32 argument home area above the entry frame
        // (measured in the osCreateThread bodies of two corpus titles). The
        // entry function homes `a0` at `0(caller sp)`; without the reservation
        // that store lands on whatever the game placed just above its stack.
        let initial_sp = (sp as u32 as i32 as i64 - 16) as u64;
        let priority = read_stack_word(rdram, ctx.r29, 0x14) as Priority;
        #[cfg(feature = "recomp-rs")]
        let initial_recompiled_status = crate::recompiled::take_pending_osthread_status();

        // Libultra's OSId is an informational tag, not a key: thread identity on
        // real hardware is the OSThread struct pointer, and NWXE's retail boot
        // legitimately creates two live threads with id 3 once resident `.data`
        // is faithfully seeded (docs/BOOT-NOTES-WM2000.md, 2026-07-19). The
        // executor keys threads by number, so a colliding OSId gets a synthetic
        // internal id; every later thread op resolves through the OSThread*
        // handle anyway, and `osGetThreadId` reads `thread_guest_ids` so the
        // guest-visible OSId stays exactly what this call supplied.
        let id: ThreadId = if with_executor(|exec| exec.thread_exists(requested_osid)) {
            with_host(|host| {
                let id = host.next_synthetic_thread_id;
                host.next_synthetic_thread_id += 1;
                id
            })
        } else {
            requested_osid
        };

        with_host(|host| {
            host.thread_handles.insert(thread_handle.offset(), id);
            host.thread_handle_vrams.insert(id, ctx.r4 as u32);
            host.thread_guest_ids.insert(id, requested_osid);
        });
        if crate::boot_probe_enabled() {
            eprintln!(
                "[boot-probe] osCreateThread(id={requested_osid} -> {id:#x}, entry={entry_vram:#010x}, sp={sp:#010x}, pri={priority})"
            );
        }

        // rdram is one shared allocation for the whole process lifetime
        // (docs/DESIGN.md section 3) -- capturing its raw pointer in this
        // 'static closure is sound on that basis; the closure itself only runs
        // while the process's one Rdram buffer is still alive (the executor and
        // this pointer share the same lifetime, the whole process).
        let rdram_addr = rdram as usize;
        let thread_handle_gpr = ctx.r4;
        let initial_rcp_interrupt_mask = fn64_runtime::SavedRcpInterruptMask::from_bits(0x3f)
            .expect("all six RCP interrupt sources fit the saved-mask type");

        with_executor(|exec| {
            exec.create_thread_with_saved_rcp_interrupt_mask(
                id,
                priority,
                initial_rcp_interrupt_mask,
                move |yielder, first_input| {
                    let rdram_ptr = rdram_addr as *mut u8;
                    with_active_yielder(id, rdram_ptr, yielder, || {
                        let _ = first_input; // Resume::Start; nothing to hand back at thread entry
                        // First dispatch happens here, after `osStartThread`, so
                        // context writes made after `osCreateThread` are visible.
                        let dispatch_gprs =
                            unsafe { OsThreadDispatchGprs::read(rdram_ptr, thread_handle_gpr) };
                        #[cfg(feature = "recomp-rs")]
                        if unsafe {
                            recompiled::run_registered_entry(
                                rdram_ptr,
                                entry_vram,
                                arg,
                                initial_sp,
                                initial_recompiled_status,
                                dispatch_gprs,
                            )
                        } {
                            return;
                        }
                        let func_ptr = get_function(entry_vram as i32);
                        let entry: RecompFunc = unsafe { std::mem::transmute(func_ptr) };
                        let mut entry_ctx = RecompContext::zeroed();
                        entry_ctx.arm_fpr_alias();
                        entry_ctx.set_gprs(dispatch_gprs.gprs());
                        entry_ctx.r4 = arg;
                        // r29 ($sp) MUST be the real stack pointer osCreateThread's
                        // caller supplied (this shim's own `sp` argument, per o32
                        // ABI/libultra's documented "osCreateThread(t, id, entry,
                        // arg, sp, pri)" signature) -- a zeroed r29 was a REAL bug,
                        // first caught by examples/wm2000-boot's actual boot run
                        // (EXC_BAD_ACCESS at `MEM_W(0x18, ctx->r29)` in the second
                        // real thread's entry function, func_800004D0, writing to
                        // address ~0x6_b1ff_fff8 == a near-zero r29 plus a small
                        // stack-frame offset wrapping through the KSEG0 subtraction
                        // math). Every real OSThread has its own dedicated stack;
                        // this crate doesn't allocate/manage that memory region
                        // itself (the game's own static/heap-allocated stack buffer
                        // the ROM passed as `sp` IS the real backing store, already
                        // part of the shared rdram buffer), so using the real `sp`
                        // value directly is correct, not a placeholder.
                        entry_ctx.r29 = initial_sp;
                        let entry_ctx_ptr = &mut entry_ctx as *mut RecompContext;
                        with_legacy_recomp_context(&mut entry_ctx, || unsafe {
                            entry(rdram_ptr, entry_ctx_ptr)
                        });
                    });
                },
            );
        });
    })
}

/// `osStartThread(OSThread *t)` -- `a0`=t (`ctx->r4`, the SAME `OSThread*`
/// rdram address passed to the matching `osCreateThread` call, per real
/// call-site evidence -- see `osCreateThread_recomp`'s doc comment for the
/// correction this wave made). Looked up through `HostState::thread_handles`
/// (populated by `osCreateThread_recomp`) to recover the real `OSId`
/// `Executor::start_thread` is keyed on.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osStartThread_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osStartThread_recomp", || {
        let ctx = unsafe { &*ctx };
        let id = resolve_thread_arg(ctx.r4, "osStartThread_recomp");
        // Starting a live thread that is not stopped schedules nothing, so
        // there is no scheduling boundary to honour.
        let preempts_caller = with_executor(|exec| {
            exec.start_thread(id)
                && exec.current_thread().is_none_or(|caller| {
                    exec.peek_next_priority()
                        .is_some_and(|next| next > exec.thread_pri(caller))
                })
        });
        if preempts_caller && ACTIVE_YIELDER.with(|active| active.get().is_some()) {
            // Interleaving closed here: caller starts higher-priority B -> caller
            // returns from the host shim and reaches its next guest instruction
            // before B runs. The libultra scheduling boundary must return control
            // to the executor first; its priority queue then chooses B. When no
            // runnable thread outranks the caller (B does not, or B re-blocked
            // on its restored wait), libultra's osStartThread does not yield.
            let resumed = suspend_active_coroutine(Yield::PauseSelf);
            assert_eq!(
                resumed,
                Resume::Continue,
                "osStartThread_recomp: voluntary scheduling boundary resumed with {resumed:?}"
            );
        }
    })
}

/// `osSetThreadPri(OSThread *t, OSPri pri)` -- `a0`=t (`ctx->r4`), `a1`=pri
/// (`ctx->r5`). Per the public libultra manual's documented convention (and
/// a real call site, `funcs_0.c` asm 0x80000598-0x8000059C:
/// `osSetThreadPri(a0=0, a1=0)`), `t == NULL` means "the CALLING thread
/// itself," not "thread id 0" -- resolved via `resolve_thread_arg`, which
/// treats a null/zero handle as `current_thread_id`, matching that
/// documented semantic rather than the "OSId 0" misreading a prior wave's
/// version of this shim would have made (see `osCreateThread_recomp`'s doc
/// comment for the sibling `osStartThread` bug this same real call-site
/// evidence surfaced).
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osSetThreadPri_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osSetThreadPri_recomp", || {
        let ctx = unsafe { &*ctx };
        let target = resolve_thread_arg(ctx.r4, "osSetThreadPri_recomp");
        let pri = ctx.r5 as Priority;
        with_executor(|exec| exec.set_thread_pri(target, pri));
    })
}

/// `osGetThreadPri(OSThread *t) -> OSPri` -- `a0`=`ctx->r4`, resolved via
/// `resolve_thread_arg` (same `OSThread*`-handle-lookup / `NULL`-means-
/// current-thread convention as `osSetThreadPri_recomp`, not an `OSId`
/// passed directly -- see that shim's doc comment). This symbol is a direct
/// `FuncEntry.func` slot in `recomp_overlays.inl` (N64Recomp skips codegen
/// for it entirely, per `games/NWXE/profile.toml`'s rung-3 identification
/// of `func_800322D0` as `osGetThreadPri`, byte-shape matched vs Revenge's
/// `func_80026DB0`). Returns the priority in `ctx->r2` (`$v0`), the o32
/// single-word return convention every other shim in this file already
/// uses.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osGetThreadPri_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osGetThreadPri_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let target = resolve_thread_arg(ctx.r4, "osGetThreadPri_recomp");
        let pri = with_executor(|exec| exec.thread_pri(target));
        ctx.r2 = pri as u64;
    })
}

/// Resolve an `OSThread*` argument (as every real call site in this
/// milestone's evidence actually passes -- see `osCreateThread_recomp`'s
/// doc comment) to the `ThreadId` `Executor` is keyed on. A zero/null
/// handle means "the calling thread itself" (public libultra manual's
/// documented convention for `t == NULL` across the thread-manager API,
/// confirmed load-bearing by the real `osSetThreadPri(a0=0, ...)` call site
/// in `funcs_0.c`), resolved via `current_thread_id`. A nonzero handle is
/// looked up in `HostState::thread_handles`; a handle never seen by
/// `osCreateThread_recomp` is a loud, named panic (per `AGENTS.md`) rather
/// than a silently-guessed id.
fn resolve_thread_arg(raw: u64, shim: &str) -> ThreadId {
    if raw == 0 {
        return current_thread_id(shim);
    }
    let handle = RdramAddr::from_gpr(raw).offset();
    with_host(|host| {
        host.thread_handles
            .get(&handle)
            .copied()
            .unwrap_or_else(|| {
                panic!(
                    "{shim}: OSThread* handle {handle:#010x} was never registered by \
                 osCreateThread_recomp -- either this handle is garbage, or a thread was \
                 created through a path this crate doesn't yet model."
                )
            })
    })
}

/// `osGetThreadId(OSThread *t) -> OSId` -- `a0`=`ctx->r4`. Resolved via
/// `resolve_thread_arg` (same `NULL`-means-current-thread convention as
/// `osGetThreadPri_recomp`/`osSetThreadPri_recomp` -- the public libultra
/// manual documents the same `t == NULL` convention for this call too).
/// The executor `ThreadId` is USUALLY the real `OSId`, but not always:
/// on an OSId collision `osCreateThread_recomp` keys the executor by a
/// synthetic id (OSIds carry no uniqueness contract on real hardware --
/// see that shim's collision comment), so this consults
/// `HostState::thread_guest_ids` to return the OSId the guest actually
/// supplied. Threads registered outside `osCreateThread_recomp` (tests,
/// boot hosts) have no entry and fall back to the id itself. Real call
/// sites: `games/OOTU/RecompiledFuncs/funcs_0.c:4152`, `funcs_56.c:643`.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osGetThreadId_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osGetThreadId_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let target = resolve_thread_arg(ctx.r4, "osGetThreadId_recomp");
        let osid = with_host(|host| host.thread_guest_ids.get(&target).copied()).unwrap_or(target);
        ctx.r2 = osid as u64;
    })
}

/// `osDestroyThread(OSThread *t)` -- `a0`=`ctx->r4`, resolved via
/// `resolve_thread_arg` (same `OSThread*`-handle convention as every other
/// thread-lifecycle shim in this file). No real `jal` call site in this
/// corpus (function-table slot, `recomp_overlays.inl:60`) -- per
/// BOOT-PLAN.md's own "not needed for the FIRST frame, needed for clean
/// shutdown/reset handling" note, this is reachable only off the NMI/reset
/// path, not the first-frame boot ladder. Implemented for real (thin
/// wrapper over `Executor::destroy_thread`, already real machinery) rather
/// than loud-trapped, since a real handler existing costs nothing extra
/// and this crate already exposes the exact primitive needed.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osDestroyThread_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osDestroyThread_recomp", || {
        let ctx = unsafe { &*ctx };
        let target = resolve_thread_arg(ctx.r4, "osDestroyThread_recomp");
        with_executor(|exec| exec.destroy_thread(target));
    })
}

/// `osStopThread(OSThread *t)` parks the current coroutine when `t` is NULL
/// or its own handle. The libultra Functions Reference specifies dispatch
/// to the next runnable thread when the caller stops itself.
/// Stopping another thread leaves the caller running.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osStopThread_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osStopThread_recomp", || {
        let ctx = unsafe { &*ctx };
        let target = resolve_thread_arg(ctx.r4, "osStopThread_recomp");
        if ACTIVE_THREAD_ID.with(|active| active.get() == Some(target)) {
            let resumed = suspend_active_coroutine(Yield::StopSelf);
            assert_eq!(
                resumed,
                Resume::Continue,
                "osStopThread_recomp: self-stop resumed with {resumed:?}"
            );
        } else {
            with_executor(|exec| exec.stop_thread(target));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    /// Generated C emits `pause_self()` for guest self-branch hangs with no
    /// loop back, so the thread must remain parked until an explicit start.
    #[test]
    fn pause_self_parks_via_real_executor_until_explicit_restart() {
        let fell_through = std::rc::Rc::new(std::cell::RefCell::new(0));
        let fell_through2 = fell_through.clone();
        spawn_test_thread(100, 5, move || {
            pause_self(std::ptr::null_mut());
            *fell_through2.borrow_mut() += 1;
        });
        assert!(run_one_step());
        assert_eq!(*fell_through.borrow(), 0);
        for _ in 0..10 {
            run_one_step();
        }
        assert_eq!(*fell_through.borrow(), 0);
        with_executor(|exec| exec.start_thread(100));
        assert!(run_one_step());
        assert_eq!(*fell_through.borrow(), 1);
    }

    /// Test-only helper: register an `OSThread*` handle -> `OSId` mapping,
    /// the same state `osCreateThread_recomp` populates for real, so tests
    /// that want to drive `osStartThread_recomp`/`osSetThreadPri_recomp`/
    /// `osGetThreadPri_recomp` via a handle (matching real call-site
    /// evidence -- see `osCreateThread_recomp`'s doc comment) don't need to
    /// go through the full `osCreateThread_recomp` dispatch machinery when
    /// they only care about the handle-resolution behavior itself.
    fn register_test_thread_handle(handle_vram: u64, id: ThreadId) {
        let handle = RdramAddr::from_gpr(handle_vram).offset();
        with_host(|host| {
            host.thread_handles.insert(handle, id);
        });
    }

    #[test]
    fn os_stop_thread_parks_self_until_another_thread_restarts_it() {
        for (id, handle, stop_arg) in [(300, 0x8000_0300, 0), (302, 0x8000_0302, 0x8000_0302)] {
            let order = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let caller_order = order.clone();
            spawn_test_thread(id, 20, move || {
                caller_order.borrow_mut().push("before-stop");
                let mut ctx = ctx_with(stop_arg, 0, 0);
                unsafe { osStopThread_recomp(std::ptr::null_mut(), &mut ctx) };
                caller_order.borrow_mut().push("after-restart");
            });
            register_test_thread_handle(handle, id);
            let restarter_order = order.clone();
            spawn_test_thread(id + 1, 10, move || {
                restarter_order.borrow_mut().push("restart");
                let mut ctx = ctx_with(handle, 0, 0);
                unsafe { osStartThread_recomp(std::ptr::null_mut(), &mut ctx) };
            });
            assert!(run_one_step());
            assert_eq!(*order.borrow(), ["before-stop"]);
            run_to_idle_with_yielder_plumbing();
            assert_eq!(*order.borrow(), ["before-stop", "restart", "after-restart"]);
        }
    }

    #[test]
    fn set_thread_pri_takes_effect_on_run_queue_order() {
        spawn_test_thread(200, 1, || {});
        register_test_thread_handle(0x8000_0200, 200);
        let mut ctx = ctx_with(0x8000_0200, 50, 0);
        unsafe { osSetThreadPri_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
        with_executor(|exec| {
            assert_eq!(exec.thread_pri(200), 50);
        });
    }

    #[test]
    fn start_thread_yields_before_caller_continues_to_higher_priority_guest() {
        let order = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let child_order = order.clone();
        with_executor(|exec| {
            exec.create_thread(302, 20, move |yielder, first_input| {
                with_active_yielder(302, std::ptr::null_mut(), yielder, || {
                    assert_eq!(first_input, Resume::Start);
                    child_order.borrow_mut().push("child");
                });
            });
        });
        register_test_thread_handle(0x8000_0302, 302);

        let caller_order = order.clone();
        spawn_test_thread(301, 10, move || {
            caller_order.borrow_mut().push("caller-before");
            let mut ctx = ctx_with(0x8000_0302, 0, 0);
            unsafe { osStartThread_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
            caller_order.borrow_mut().push("caller-after");
        });
        run_to_idle_with_yielder_plumbing();

        assert_eq!(
            *order.borrow(),
            vec!["caller-before", "child", "caller-after"]
        );
    }

    #[test]
    fn start_thread_of_an_equal_priority_guest_does_not_yield() {
        let order = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let child_order = order.clone();
        with_executor(|exec| {
            exec.create_thread(402, 10, move |yielder, _| {
                with_active_yielder(402, std::ptr::null_mut(), yielder, || {
                    child_order.borrow_mut().push("child");
                });
            });
        });
        register_test_thread_handle(0x8000_0402, 402);

        let caller_order = order.clone();
        spawn_test_thread(401, 10, move || {
            caller_order.borrow_mut().push("caller-before");
            let mut ctx = ctx_with(0x8000_0402, 0, 0);
            unsafe { osStartThread_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
            caller_order.borrow_mut().push("caller-after");
        });
        run_to_idle_with_yielder_plumbing();

        assert_eq!(
            *order.borrow(),
            vec!["caller-before", "caller-after", "child"],
            "libultra's osStartThread yields only to a higher priority"
        );
    }

    #[test]
    fn start_thread_whose_higher_priority_target_reblocks_does_not_yield() {
        let queue = RdramAddr::from_offset(0x3000);
        with_executor(|exec| {
            exec.create_mesg_queue(queue, 1);
            exec.create_thread(413, 20, move |yielder, _| {
                let _ = yielder.suspend(Yield::BlockOnRecv {
                    mq_addr: queue,
                    may_block: true,
                });
            });
            exec.start_thread(413);
        });
        assert!(run_one_step(), "413 blocks receiving");
        with_executor(|exec| exec.stop_thread(413));
        register_test_thread_handle(0x8000_0413, 413);

        let order = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let caller_order = order.clone();
        spawn_test_thread(411, 10, move || {
            caller_order.borrow_mut().push("caller-before");
            let mut ctx = ctx_with(0x8000_0413, 0, 0);
            unsafe { osStartThread_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
            caller_order.borrow_mut().push("caller-after");
        });
        let peer_order = order.clone();
        spawn_test_thread(412, 10, move || peer_order.borrow_mut().push("peer"));
        run_to_idle_with_yielder_plumbing();

        assert_eq!(
            *order.borrow(),
            vec!["caller-before", "caller-after", "peer"],
            "a restarted target that re-blocks leaves the caller running"
        );
    }

    #[test]
    fn set_thread_pri_with_null_handle_targets_the_calling_thread() {
        let applied_pri = std::rc::Rc::new(std::cell::RefCell::new(None));
        let applied_pri2 = applied_pri.clone();
        spawn_test_thread(201, 1, move || {
            let mut ctx = ctx_with(0, 77, 0); // t=NULL -> self
            unsafe { osSetThreadPri_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
            with_executor(|exec| {
                *applied_pri2.borrow_mut() = Some(exec.thread_pri(201));
            });
        });
        run_to_idle_with_yielder_plumbing();
        assert_eq!(*applied_pri.borrow(), Some(77));
    }

    #[test]
    fn get_thread_pri_resolves_a_real_handle() {
        spawn_test_thread(202, 33, || {});
        register_test_thread_handle(0x8000_0202, 202);
        let mut ctx = ctx_with(0x8000_0202, 0, 0);
        unsafe { osGetThreadPri_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
        assert_eq!(ctx.r2, 33);
    }

    #[test]
    fn get_thread_id_resolves_a_real_handle_to_its_real_osid() {
        spawn_test_thread(203, 10, || {});
        register_test_thread_handle(0x8000_0203, 203);
        let mut ctx = ctx_with(0x8000_0203, 0, 0);
        unsafe { osGetThreadId_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
        assert_eq!(ctx.r2, 203);
    }

    #[test]
    fn get_thread_id_with_null_handle_resolves_current_thread() {
        let observed = std::rc::Rc::new(std::cell::RefCell::new(None));
        let observed2 = observed.clone();
        spawn_test_thread(204, 10, move || {
            let mut ctx = ctx_with(0, 0, 0);
            unsafe { osGetThreadId_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
            *observed2.borrow_mut() = Some(ctx.r2);
        });
        run_to_idle_with_yielder_plumbing();
        assert_eq!(*observed.borrow(), Some(204));
    }

    #[test]
    fn colliding_osids_create_two_distinct_threads_and_keep_the_guest_osid() {
        // NWXE's retail boot creates two live threads with OSId 3 once
        // resident .data is faithfully seeded (docs/BOOT-NOTES-WM2000.md,
        // 2026-07-19): OSId carries no uniqueness contract on hardware.
        let rdram = process_lifetime_rdram();
        fn create(rdram: &mut [u8], handle: u64) {
            let mut ctx = ctx_zeroed();
            ctx.r4 = handle;
            ctx.r5 = 3; // the same OSId both times
            ctx.r6 = 0x8030_0000;
            ctx.r29 = 0xFFFF_FFFF_8000_2000;
            let sp_slot = RdramAddr::from_gpr(ctx.r29.wrapping_add(0x10)).offset() as usize;
            rdram[sp_slot..sp_slot + 4].copy_from_slice(&0x8000_1000u32.to_ne_bytes());
            unsafe { osCreateThread_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
        }
        create(rdram, 0x8006_0000);
        create(rdram, 0x8006_0200);

        let first = resolve_thread_arg(0x8006_0000, "collision test");
        let second = resolve_thread_arg(0x8006_0200, "collision test");
        assert_eq!(first, 3, "first create keeps its requested OSId");
        assert_ne!(second, 3, "colliding OSId must get a synthetic executor id");
        with_executor(|exec| {
            assert!(exec.thread_exists(first));
            assert!(exec.thread_exists(second));
        });

        // Both handles report the guest-visible OSId the game supplied.
        for handle in [0x8006_0000u64, 0x8006_0200] {
            let mut ctx = ctx_with(handle, 0, 0);
            unsafe { osGetThreadId_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
            assert_eq!(ctx.r2, 3, "guest-visible OSId must be preserved");
        }
    }

    // osStartThread_recomp is a plain `extern "C" fn` -- same subprocess-abort
    // pattern as every other loud-trap test in this file (a panic across an
    // extern "C" boundary aborts, it does not unwind, so `#[should_panic]`
    // would abort the whole test harness rather than being caught).
    #[test]
    fn os_start_thread_with_unregistered_handle_panics_loudly() {
        assert_subprocess_aborts(
            "thread::tests::__os_start_thread_unregistered_handle_abort_subprocess_entry",
            "osStartThread_recomp",
        );
    }

    #[test]
    #[ignore]
    fn __os_start_thread_unregistered_handle_abort_subprocess_entry() {
        if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
            let mut ctx = ctx_with(0x8000_9999, 0, 0);
            unsafe { osStartThread_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
        }
    }

    #[no_mangle]
    unsafe extern "C" fn test_func_entry(rdram: *mut u8, ctx: *mut RecompContext) {
        crate::guest_crash::guest_boundary("test_func_entry", || {
            let ctx = unsafe { &mut *ctx };
            // Marker: double the arg and write it back to r2 ($v0) so the test
            // can observe the real entry point actually ran.
            ctx.r2 = ctx.r4 * 2;
            let _ = rdram;
        })
    }

    /// Real regression test for the `entry_ctx.r29` (stack pointer) bug
    /// `examples/wm2000-boot`'s boot run surfaced: a spawned thread's own
    /// entry point writing to its OWN stack frame via `MEM_W(offset,
    /// ctx->r29)` -- exactly what real generated code
    /// (`func_800004D0`'s `MEM_W(0X18, ctx->r29) = ctx->r16`) does as its
    /// first real instruction. Before the fix, `entry_ctx.r29` was always
    /// zero (never seeded from `osCreateThread`'s real `sp` argument),
    /// which crashed with an out-of-bounds/garbage rdram write the moment
    /// any real thread entry point touched its own stack.
    #[no_mangle]
    unsafe extern "C" fn test_stack_writing_entry(rdram: *mut u8, ctx: *mut RecompContext) {
        crate::guest_crash::guest_boundary("test_stack_writing_entry", || {
            let ctx = unsafe { &mut *ctx };
            // Mirrors func_800004D0's own first real instruction shape.
            unsafe {
                let addr = RdramAddr::from_gpr(ctx.r29.wrapping_add(0x18));
                std::ptr::copy_nonoverlapping(
                    (0xCAFEu32).to_ne_bytes().as_ptr(),
                    rdram.add(addr.offset() as usize),
                    4,
                );
            }
        })
    }

    #[test]
    fn os_create_thread_seeds_a_real_stack_pointer_not_zero() {
        let func_ptr: RecompFunc = test_stack_writing_entry;
        let idx = unsafe { register_section(0, 0x8030_0000, 0x10, &[(0x0, 4, func_ptr)]) };
        set_section_loaded(idx);

        // A real, nonzero stack region within rdram -- well clear of
        // rdram's start, matching a real OSThread's dedicated stack buffer.
        let rdram = process_lifetime_rdram();
        let sp_vram: u64 = 0x8000_1000; // rdram offset 0x1000

        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8006_0000; // OSThread* handle
        ctx.r5 = 500; // id
        ctx.r6 = 0x8030_0000; // entry vram
        ctx.r7 = 0; // arg
        ctx.r29 = 0xFFFF_FFFF_8000_2000; // this call's OWN sp (unrelated)
                                         // sp argument (stack-passed at ctx.r29+0x10): the NEW thread's sp.
        let sp_slot = RdramAddr::from_gpr(ctx.r29.wrapping_add(0x10)).offset() as usize;
        rdram[sp_slot..sp_slot + 4].copy_from_slice(&(sp_vram as u32).to_ne_bytes());

        unsafe { osCreateThread_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
        unsafe {
            let mut start_ctx = ctx_zeroed();
            start_ctx.r4 = 0x8006_0000;
            osStartThread_recomp(rdram.as_mut_ptr(), &mut start_ctx as *mut _);
        }
        run_to_idle();

        // The spawned thread wrote 0xCAFE at (sp_vram - 0x10 + 0x18) ==
        // rdram offset 0x1008: libultra reserves the 16-byte o32 argument
        // home area below the supplied stack top. Reaching this point at all
        // (no EXC_BAD_ACCESS) AND seeing the marker both prove r29 was the
        // real stack, not a zeroed placeholder.
        let written = u32::from_ne_bytes(rdram[0x1008..0x100C].try_into().unwrap());
        assert_eq!(written, 0xCAFE);
        assert_eq!(u32::from_ne_bytes(rdram[0x1018..0x101C].try_into().unwrap()), 0);
        set_section_unloaded(idx);
    }

    #[test]
    fn get_function_resolves_a_registered_section_and_os_create_thread_calls_it_for_real() {
        let func_ptr: RecompFunc = test_func_entry;
        let idx = unsafe { register_section(0, 0x8010_0000, 0x10, &[(0x0, 4, func_ptr)]) };
        set_section_loaded(idx);

        let resolved = get_function(0x8010_0000u32 as i32);
        assert_eq!(resolved as usize, func_ptr as usize);

        // Now drive it through the real osCreateThread_recomp dispatch path.
        // a0 (r4) is the OSThread* handle -- a real, nonzero rdram address,
        // per the real call-site evidence in osCreateThread_recomp's doc
        // comment (NOT the same value as the OSId in r5).
        let thread_handle_vram: u64 = 0x8004_8BC0;
        let mut ctx = ctx_zeroed();
        ctx.r4 = thread_handle_vram;
        ctx.r5 = 300; // id
        ctx.r6 = 0x8010_0000; // entry vram
        ctx.r7 = 21; // arg
        ctx.r29 = 0xFFFF_FFFF_8000_0000; // sp (a fake, zeroed rdram region)
        let rdram = process_lifetime_rdram();
        // priority read from stack at sp+0x14: leave zeroed -> priority 0.
        unsafe { osCreateThread_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
        unsafe {
            let mut start_ctx = ctx_zeroed();
            // SAME OSThread* handle osCreateThread_recomp was called with,
            // never the OSId again -- matching real disassembly evidence.
            start_ctx.r4 = thread_handle_vram;
            osStartThread_recomp(rdram.as_mut_ptr(), &mut start_ctx as *mut _);
        }
        run_to_idle();
        // If the real entry point ran, it doubled arg=21 into its own ctx.r2
        // -- not observable here (that ctx was thread-local to the closure),
        // but reaching run_to_idle() without panicking already proves
        // get_function resolved a real function pointer and it executed
        // (test_func_entry doesn't panic; an unresolved/garbage pointer
        // would have segfaulted the test process instead of returning).
        set_section_unloaded(idx);
    }

    /// Regression test for the real reentrancy bug `examples/wm2000-boot`'s
    /// boot harness surfaced (recomp_entrypoint's very first real
    /// `osCreateThread` call, made from INSIDE a coroutine already being
    /// resumed by `Executor::run_one_step`'s own `with_executor` call):
    /// before this wave's `ReentrantCell` fix, a thread's own entry point
    /// calling any shim that itself calls `with_executor` (e.g.
    /// `osCreateThread_recomp`, `osSetEventMesg_recomp`) panicked with
    /// "RefCell already borrowed" the moment it ran as part of a resume,
    /// not just when called standalone (which the OLDER test above only
    /// exercised). This test reproduces that exact nested shape: thread A's
    /// body calls `osCreateThread_recomp` (spawning thread B) while thread
    /// A is itself running inside `run_one_step`'s resume.
    #[test]
    fn a_running_threads_own_body_can_call_os_create_thread_recomp_without_reentrancy_panic() {
        let func_ptr: RecompFunc = test_func_entry;
        let idx = unsafe { register_section(0, 0x8020_0000, 0x10, &[(0x0, 4, func_ptr)]) };
        set_section_loaded(idx);

        spawn_test_thread(400, 5, move || {
            // This runs INSIDE Executor::run_one_step's thread.resume(..)
            // call, itself inside an outer with_executor(..) borrow -- the
            // exact nested shape that used to panic.
            let inner_handle_vram: u64 = 0x8005_1234;
            let mut create_ctx = ctx_zeroed();
            create_ctx.r4 = inner_handle_vram; // OSThread* handle
            create_ctx.r5 = 401; // id
            create_ctx.r6 = 0x8020_0000; // entry vram
            create_ctx.r7 = 7; // arg
            create_ctx.r29 = 0xFFFF_FFFF_8000_0000;
            let inner_rdram = process_lifetime_rdram();
            unsafe { osCreateThread_recomp(inner_rdram.as_mut_ptr(), &mut create_ctx as *mut _) };
            let mut start_ctx = ctx_zeroed();
            start_ctx.r4 = inner_handle_vram; // SAME handle, not the OSId
            unsafe { osStartThread_recomp(inner_rdram.as_mut_ptr(), &mut start_ctx as *mut _) };
        });

        run_to_idle();
        // Reaching here without a "RefCell already borrowed" panic (or the
        // SIGABRT that follows one across an extern "C" boundary) is the
        // whole assertion -- both thread 400 (outer) and thread 401 (spawned
        // from inside 400's own resume) must have run to completion.
        with_executor(|exec| {
            assert!(exec.is_thread_dead(400));
            assert!(exec.is_thread_dead(401));
        });
        set_section_unloaded(idx);
    }

    #[test]
    fn boot_thread_at_bootstrap_priority_is_preempted_by_os_start_thread() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static SPAWNED_RAN_BEFORE_BOOT_RESUMED: AtomicBool = AtomicBool::new(false);
        static SPAWNED_RAN: AtomicBool = AtomicBool::new(false);

        unsafe extern "C" fn idle_init_entry(_rdram: *mut u8, _ctx: *mut RecompContext) {
            SPAWNED_RAN.store(true, Ordering::SeqCst);
        }

        let func_ptr: RecompFunc = idle_init_entry;
        let idx = unsafe { register_section(0, 0x8024_0000, 0x10, &[(0x0, 4, func_ptr)]) };
        set_section_loaded(idx);

        // Both `OS_PRIORITY_IDLE` (0) and a mid-priority child (5) strictly
        // outrank `BOOTSTRAP_THREAD_PRIORITY` (-1) and must preempt `boot()`.
        // The control case (`boot_pri = 10`, `child_pri = 5`) verifies that
        // the legacy priority-10 boot thread would NOT have been preempted by
        // `child_pri = 5`.
        for (case_idx, boot_pri, child_pri, expect_preempt) in [
            (0u32, fn64_runtime::BOOTSTRAP_THREAD_PRIORITY, fn64_runtime::OS_PRIORITY_IDLE, true),
            (1u32, fn64_runtime::BOOTSTRAP_THREAD_PRIORITY, 5, true),
            (2u32, 10, 5, false),
        ] {
            SPAWNED_RAN.store(false, Ordering::SeqCst);
            SPAWNED_RAN_BEFORE_BOOT_RESUMED.store(false, Ordering::SeqCst);
            let boot_id = 600 + case_idx * 2;
            let child_id = boot_id + 1;
            let handle_vram = 0x8007_0000u64 + u64::from(case_idx) * 0x200;

            spawn_test_thread(boot_id, boot_pri, move || {
                let rdram = process_lifetime_rdram();
                let mut create_ctx = ctx_zeroed();
                create_ctx.r4 = handle_vram;
                create_ctx.r5 = u64::from(child_id);
                create_ctx.r6 = 0x8024_0000;
                create_ctx.r7 = 0;
                create_ctx.r29 = 0xFFFF_FFFF_8000_0000;
                // 6th o32 argument `pri` lives at `$sp + 0x14`.
                let pri_slot = RdramAddr::from_gpr(create_ctx.r29.wrapping_add(0x14)).offset() as usize;
                rdram[pri_slot..pri_slot + 4].copy_from_slice(&child_pri.to_ne_bytes());
                unsafe {
                    osCreateThread_recomp(rdram.as_mut_ptr(), &mut create_ctx as *mut _);
                }
                let mut start_ctx = ctx_zeroed();
                start_ctx.r4 = handle_vram;
                unsafe {
                    osStartThread_recomp(rdram.as_mut_ptr(), &mut start_ctx as *mut _);
                }
                SPAWNED_RAN_BEFORE_BOOT_RESUMED.store(SPAWNED_RAN.load(Ordering::SeqCst), Ordering::SeqCst);
            });

            run_to_idle();
            assert_eq!(
                SPAWNED_RAN_BEFORE_BOOT_RESUMED.load(Ordering::SeqCst),
                expect_preempt,
                "boot_pri={boot_pri}, child_pri={child_pri}: expected preempt={expect_preempt}"
            );
            assert!(
                SPAWNED_RAN.load(Ordering::SeqCst),
                "spawned thread must still run to completion"
            );
        }

        set_section_unloaded(idx);
    }

    #[no_mangle]
    unsafe extern "C" fn test_dispatch_register_probe_entry(
        rdram: *mut u8,
        ctx: *mut RecompContext,
    ) {
        crate::guest_crash::guest_boundary("test_dispatch_register_probe_entry", || {
            let ctx = unsafe { &*ctx };
            // Record what the entry observed in $gp, $s0, $a0, $sp and $ra.
            for (slot, value) in [ctx.r28, ctx.r16, ctx.r4, ctx.r29, ctx.r31]
                .into_iter()
                .enumerate()
            {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        value.to_ne_bytes().as_ptr(),
                        rdram.add(0x3000 + 8 * slot),
                        8,
                    );
                }
            }
        })
    }

    /// A title stores its small-data base into `context.gp` between
    /// `osCreateThread` and `osStartThread`; libultra's dispatcher restores
    /// it. Before the first-dispatch context load the entry saw `$gp == 0`
    /// and faulted on its first `gp`-relative store.
    #[test]
    fn first_dispatch_traps_osthread_pointers_outside_direct_rdram() {
        let rdram = process_lifetime_rdram();
        let last_fitting = 0xFFFF_FFFF_8080_0000 - u64::from(OsThreadDispatchGprs::CONTEXT_END);
        let _ = unsafe { OsThreadDispatchGprs::read(rdram.as_mut_ptr(), last_fitting) };
        for thread in [
            0,
            0x0000_1000,
            0xFFFF_FFFF_C000_0000,
            0x0000_0001_8000_0000,
            last_fitting + 8,
        ] {
            let trapped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                OsThreadDispatchGprs::read(rdram.as_mut_ptr(), thread)
            }))
            .expect_err("a non-direct OSThread pointer must trap before any RDRAM read");
            let message = trapped.downcast_ref::<String>().expect("formatted panic");
            assert!(message.contains("is not a direct-mapped"), "{thread:#x}: {message}");
        }
    }

    #[test]
    fn first_dispatch_restores_the_osthread_context_written_after_create() {
        let func_ptr: RecompFunc = test_dispatch_register_probe_entry;
        let idx = unsafe { register_section(0, 0x8031_0000, 0x10, &[(0x0, 4, func_ptr)]) };
        set_section_loaded(idx);

        let rdram = process_lifetime_rdram();
        let handle: u64 = 0xFFFF_FFFF_8006_4000;
        let mut ctx = ctx_zeroed();
        ctx.r4 = handle;
        ctx.r5 = 510;
        ctx.r6 = 0x8031_0000;
        ctx.r7 = 0x55;
        ctx.r29 = 0xFFFF_FFFF_8000_2000;
        let sp_slot = RdramAddr::from_gpr(ctx.r29.wrapping_add(0x10)).offset() as usize;
        rdram[sp_slot..sp_slot + 4].copy_from_slice(&0x8000_1800u32.to_ne_bytes());
        unsafe { osCreateThread_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };

        // context.gp (OSThread + 0xe8) and context.s0 (OSThread + 0x98), as
        // two big-endian-ordered 32-bit halves of each 64-bit slot.
        let write_slot = |rdram: &mut [u8], offset: usize, value: u64| {
            let base = 0x6_4000 + offset;
            rdram[base..base + 4].copy_from_slice(&((value >> 32) as u32).to_ne_bytes());
            rdram[base + 4..base + 8].copy_from_slice(&(value as u32).to_ne_bytes());
        };
        write_slot(rdram, 0xe8, 0xFFFF_FFFF_800B_8500);
        write_slot(rdram, 0x98, 0x1234_5678_9ABC_DEF0);
        write_slot(rdram, 0xf0, 0xFFFF_FFFF_8000_DEAD);
        write_slot(rdram, 0x100, 0xFFFF_FFFF_8000_BEEF);

        let mut start_ctx = ctx_zeroed();
        start_ctx.r4 = handle;
        unsafe { osStartThread_recomp(rdram.as_mut_ptr(), &mut start_ctx as *mut _) };
        run_to_idle();

        let observed = |slot: usize| {
            u64::from_ne_bytes(rdram[0x3000 + 8 * slot..0x3008 + 8 * slot].try_into().unwrap())
        };
        assert_eq!(observed(0), 0xFFFF_FFFF_800B_8500, "$gp from context");
        assert_eq!(observed(1), 0x1234_5678_9ABC_DEF0, "$s0 from context");
        assert_eq!(observed(2), 0x55, "$a0 is osCreateThread's arg");
        assert_eq!(observed(3), 0xFFFF_FFFF_8000_17F0, "$sp is the stack top minus 16");
        assert_eq!(observed(4), 0, "stale context.ra never reaches the C lane");
        set_section_unloaded(idx);
    }
}
