use super::*;

/// `osSetTimer(OSTimer *t, OSTime countdown, OSTime interval, OSMesgQueue
/// *mq, OSMesg msg)` -- M1-WORKLIST.md #23, T2, "verify empirically before
/// trusting without a donor cite" per the ladder. `t`=r4 (unused, same
/// OSId-style non-issue as thread shims -- this crate has no per-`OSTimer`
/// struct state; `TimerWheel::set_timer` returns its own `TimerId`, which
/// `osStopTimer_recomp` finds again through `timer_handles`).
/// `countdown` is a 64-bit `OSTime`, passed as the o32 register pair a2:a3
/// (`ctx.r6`=HIGH word, `ctx.r7`=LOW word -- MIPS big-endian even/odd pair
/// alignment for a 64-bit 2nd argument). Reassembled as `(r6 << 32) | r7`.
/// Reading only `r6` (the OLD code) got the HIGH word, which is 0 for every
/// value under 2^32 -- so OoT's own RCP-timeout timer
/// (`Graph_ExecuteAndDraw`: `osSetTimer(&timer, OS_USEC_TO_CYCLES(3000000),
/// 0, &gfxCtx->queue, 666)`) armed with countdown=0 and fired IMMEDIATELY
/// every `advance_time` tick instead of after 3 virtual seconds. Verified
/// byte-exact against the real call site
/// (`games/OOTU/RecompiledFuncs/funcs_40.c`, PC 0x800A13C0-0x800A13F4):
/// `lui $a3,0x861; ori $a3,$a3,0xC468` => a3=0x0861C468 (LOW word, the
/// 140,378,216-cycle 3s countdown), `addiu $a2,$zero,0x0` => a2=0 (HIGH).
/// `interval`/`mq`/`msg` stack-passed: interval is likewise a 64-bit pair at
/// `sp+0x10`(HIGH):`sp+0x14`(LOW), `mq` at `sp+0x18`, `msg` at `sp+0x1C`
/// (same funcs_40.c call site: `sw $t6,0x10; sw $t7,0x14; sw $a1,0x18;
/// sw $t5,0x1C`, both interval halves 0 here).
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osSetTimer_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osSetTimer_recomp", || {
        let ctx = unsafe { &*ctx };
        let timer_handle = RdramAddr::from_gpr(ctx.r4);
        let countdown = ((ctx.r6 & 0xFFFF_FFFF) << 32) | (ctx.r7 & 0xFFFF_FFFF);
        let interval_hi = read_stack_word(rdram, ctx.r29, 0x10) as u64;
        let interval_lo = read_stack_word(rdram, ctx.r29, 0x14) as u64;
        let interval = (interval_hi << 32) | interval_lo;
        let countdown_master = fn64_runtime::OsTime::new(countdown)
            .checked_duration_as_master_cycles()
            .unwrap_or_else(|| {
                panic!("osSetTimer_recomp: countdown {countdown:#x} overflows CPU master cycles")
            });
        let interval_master = fn64_runtime::OsTime::new(interval)
            .checked_duration_as_master_cycles()
            .unwrap_or_else(|| {
                panic!("osSetTimer_recomp: interval {interval:#x} overflows CPU master cycles")
            });
        let mq_addr = RdramAddr::from_gpr(read_stack_word(rdram, ctx.r29, 0x18) as u64);
        let msg = read_stack_word(rdram, ctx.r29, 0x1C) as Mesg;
        let armed_by = current_thread_id("osSetTimer_recomp");
        if crate::boot_probe_enabled() {
            eprintln!(
                "[boot-probe] osSetTimer(countdown={countdown:#x}, interval={interval:#x}, mq={:#010x}, msg={msg:#x}) by thread {armed_by:#x}",
                mq_addr.offset() + 0x8000_0000
            );
        }
        let id = with_executor(|exec| {
            exec.set_timer(
                countdown_master.get(),
                interval_master.get(),
                mq_addr,
                msg,
                armed_by,
            )
        });
        // Recorded so a later real osStopTimer(t) call (same OSTimer* handle,
        // per libultra's documented API -- OoT's boot-critical set per
        // BOOT-PLAN.md's rung-13 note) can look up the TimerWheel-internal id.
        // See `timer_handles`' doc comment for why this mirrors
        // `osCreateThread_recomp`'s `thread_handles` pattern exactly.
        with_host(|host| {
            host.timer_handles.insert(timer_handle.offset(), id);
        });
    })
}

/// `osStopTimer(OSTimer *t) -> s32` -- `a0`=`ctx->r4`, resolved via
/// `HostState::timer_handles` (same `OSTimer*`-handle-lookup convention as
/// `resolve_thread_arg`/`thread_handles`, see that field's doc comment).
///
/// Returns 0 when it cancelled a pending timer and -1 when `t` was not active.
/// The public manual declares `osStopTimer` `void`; these values are what the
/// guest's compiled routine leaves in `$v0` (read from its disassembly in the
/// #372 titles: -1 when `t->next` is NULL, 0 after the unlink), and the
/// discovery recognizer requires both. A one-shot that already fired is not
/// active.
///
/// This must be bound whenever `osSetTimer_recomp` is: the host keeps timers in
/// its own wheel and never writes the guest `OSTimer`, so a guest `osStopTimer`
/// would unlink through whatever stale words `t->next`/`t->prev` hold (#372).
///
/// A handle this crate never armed is inactive only if the guest left it
/// unlinked (`t->next == NULL`). Any other `next` means a timer armed through a
/// path this crate does not model, which is a loud panic, not a guess.
///
/// Before either answer, a `t` that is a member of a guest timer list
/// (`t->next->prev == t` and `t->prev->next == t`) was armed by a guest
/// `osSetTimer` this crate does not own: an unmodeled-census hit and a named
/// crash, because neither -1 nor a host cancel would be true (#390). Stale
/// words, such as #372's display-list pointers, do not form that membership,
/// and neither does a self-link.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osStopTimer_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osStopTimer_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let handle = RdramAddr::from_gpr(ctx.r4).offset();
        let timer = ctx.r4 as u32;
        if let Some((next, prev)) = unsafe { guest_timer_list_membership(rdram, timer) } {
            let ra = ctx.r31 as u32;
            fn64_diag::hit_words(
                fn64_diag::Kind::Unmodeled,
                "timer.stop.guest_linked",
                &[timer.into(), next.into(), prev.into(), ra.into()],
            );
            panic!(
                "osStopTimer_recomp: OSTimer* {timer:#010x} is linked into a guest timer list \
                 (next {next:#010x}, prev {prev:#010x}; called from ra {ra:#010x}): a guest \
                 osSetTimer this crate does not own armed it, so the host can neither cancel \
                 it nor report it inactive (#390)"
            );
        }
        let registered = with_host(|host| host.timer_handles.get(&handle).copied());
        let stopped = match registered {
            Some(id) => with_executor(|exec| exec.stop_timer(id)),
            None => {
                let next = unsafe { read_stack_word(rdram, ctx.r4, 0) };
                assert_eq!(
                    next, 0,
                    "osStopTimer_recomp: OSTimer* {handle:#010x} was never armed by \
                     osSetTimer_recomp, yet its next link is {next:#010x} -- a timer armed \
                     through a path this crate does not model"
                );
                false
            }
        };
        ctx.r2 = if stopped { 0 } else { u64::MAX };
    })
}

/// `(next, prev)` when `timer`'s guest links make it a member of a doubly
/// linked list. Links are compared as physical addresses, so a KSEG0 list
/// still names a timer passed through KSEG1. A self-link is the shape of an
/// empty list head, not of a member. Words outside physical RDRAM are not
/// followed. Two unrelated stale words that happen to point back at `timer`
/// are indistinguishable from membership; that reads as a guest timer.
unsafe fn guest_timer_list_membership(rdram: *mut u8, timer: u32) -> Option<(u32, u32)> {
    let physical = |vram: u32| vram & 0x1fff_ffff;
    let word = |vram: u32, offset: u32| {
        let address = vram.wrapping_add(offset);
        ((0x8000_0000..0xc000_0000).contains(&address)
            && physical(address) as usize + 4 <= fn64_runtime::rdram::DEFAULT_RDRAM_SIZE)
            .then(|| unsafe { read_stack_word(rdram, u64::from(address), 0) })
    };
    let this = physical(timer);
    let next = word(timer, 0)?;
    let prev = word(timer, 4)?;
    let member = next != 0
        && physical(next) != this
        && physical(prev) != this
        && physical(word(next, 4)?) == this
        && physical(word(prev, 0)?) == this;
    member.then_some((next, prev))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use fn64_runtime::RecvMesgOutcome;

    /// Regression: `osSetTimer`'s `OSTime countdown` is a 64-bit value passed
    /// in the o32 register pair a2:a3 (`ctx.r6`=HIGH word, `ctx.r7`=LOW word).
    /// The old shim read only `ctx.r6` (the HIGH word), which is 0 for any
    /// countdown under 2^32 -- so OoT's own 3-second RCP-timeout timer
    /// (`Graph_ExecuteAndDraw`, funcs_40.c PC 0x800A13C0: `lui $a3,0x861; ori
    /// $a3,$a3,0xC468` => a3=0x0861C468, `addiu $a2,$zero,0x0` => a2=0) armed
    /// with countdown=0 and fired IMMEDIATELY on the very next
    /// `advance_virtual_time` tick, spinning the Graph thread instead of
    /// pacing it 3 virtual seconds out. The `OSTime` duration converts to
    /// twice as many 93.75 MHz CPU master cycles.
    ///
    /// Distinguishable values: countdown 0x0861_C468 (the real 3s value, high
    /// word 0), armed at t=0; a probe at t=1000 (well before it) must NOT
    /// deliver, and a probe at twice 0x0861_C468 master cycles must. The buggy
    /// high-word-only read would deliver at t=1000 (countdown seen as 0),
    /// failing the first assert.
    #[test]
    fn os_set_timer_assembles_64bit_countdown_from_a2_a3_register_pair() {
        with_executor(|exec| *exec = fn64_runtime::Executor::new());

        // Real rdram so the stack-passed interval/mq/msg reads resolve. Leaked
        // to a 'static pointer so it stays valid across the spawned coroutine
        // that arms the timer (the arm must run inside a resumed thread body
        // so `current_thread_id` has an active id, matching real dispatch).
        let rdram: &'static mut [u8] =
            vec![0u8; fn64_runtime::RDRAM_MMIO_WINDOW_END as usize].leak();
        let rdram_ptr = rdram.as_mut_ptr();

        // The queue the timer posts to, and the message it posts.
        let mq_vram: u64 = 0xFFFF_FFFF_8006_0000;
        let mq_addr = RdramAddr::from_gpr(mq_vram);
        const TIMER_MSG: u32 = 0x1234_5678;
        with_executor(|exec| exec.create_mesg_queue(mq_addr, 4));

        // arg layout: a0=OSTimer* (r4), countdown 64-bit in a2:a3 (r6:r7),
        // interval 64-bit at sp+0x10:0x14, mq at sp+0x18, msg at sp+0x1C.
        const COUNTDOWN: u32 = 0x0861_C468; // OS_USEC_TO_CYCLES(3000000), high word 0
        let sp: u64 = 0xFFFF_FFFF_8000_4000;
        {
            let mut put = |off: u32, v: u32| {
                let o = RdramAddr::from_gpr(sp.wrapping_add(off as u64)).offset() as usize;
                rdram[o..o + 4].copy_from_slice(&v.to_ne_bytes());
            };
            put(0x10, 0); // interval HIGH = 0
            put(0x14, 0); // interval LOW  = 0 (one-shot)
            put(0x18, mq_vram as u32); // mq
            put(0x1C, TIMER_MSG); // msg
        }

        // Arm the timer from inside a resumed thread body (installs an active
        // thread id, as every real _recomp call has).
        spawn_test_thread(200, 1, move || {
            let mut ctx = ctx_zeroed();
            ctx.r4 = 0xFFFF_FFFF_8006_1000; // OSTimer* handle
            ctx.r6 = 0; // a2 = countdown HIGH word (zero for a <2^32 value)
            ctx.r7 = COUNTDOWN as u64; // a3 = countdown LOW word
            ctx.r29 = sp;
            unsafe { osSetTimer_recomp(rdram_ptr, &mut ctx as *mut _) };
        });
        run_to_idle();

        // Probe WELL before the real deadline: nothing may be delivered yet.
        // (The bug delivered here, having read countdown as 0.)
        advance_virtual_time(1000);
        with_executor(|exec| {
            assert_eq!(
                exec.recv_mesg(0, mq_addr, false),
                RecvMesgOutcome::WouldBlock,
                "a 0x0861C468-cycle countdown must NOT fire at t=1000 -- if it did, the shim \
                 read only the (zero) HIGH word of the 64-bit countdown"
            );
        });

        // Half the master-cycle duration is still before the deadline.
        advance_virtual_time(COUNTDOWN as u64);
        with_executor(|exec| {
            assert_eq!(
                exec.recv_mesg(0, mq_addr, false),
                RecvMesgOutcome::WouldBlock,
                "an OSTime countdown must not fire after only half its master-cycle duration"
            );
        });

        // Advance to the converted master-cycle deadline: now it fires once.
        advance_virtual_time(u64::from(COUNTDOWN) * 2);
        with_executor(|exec| {
            assert_eq!(
                exec.recv_mesg(0, mq_addr, false),
                RecvMesgOutcome::Delivered(TIMER_MSG),
                "the timer must fire at its true 64-bit deadline"
            );
        });
    }

    const STOP_SP: u64 = 0xFFFF_FFFF_8000_5000;

    /// Physical RDRAM only: every address these tests touch is below 8 MiB.
    fn test_rdram() -> Vec<u8> {
        vec![0u8; 8 << 20]
    }

    fn put_word(rdram: *mut u8, vram: u64, value: u32) {
        let o = RdramAddr::from_gpr(vram).offset() as usize;
        let bytes = value.to_ne_bytes();
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), rdram.add(o), 4) };
    }

    /// Arm `timer` through the host shim with a `countdown`-count one-shot
    /// posting to `mq_vram`.
    fn arm_one_shot(rdram_ptr: *mut u8, timer: u64, mq_vram: u64, countdown: u32) {
        put_word(rdram_ptr, STOP_SP + 0x10, 0);
        put_word(rdram_ptr, STOP_SP + 0x14, 0);
        put_word(rdram_ptr, STOP_SP + 0x18, mq_vram as u32);
        put_word(rdram_ptr, STOP_SP + 0x1C, 0x77);
        let rdram_addr = rdram_ptr as usize;
        spawn_test_thread(201, 1, move || {
            let mut ctx = ctx_zeroed();
            ctx.r4 = timer;
            ctx.r7 = u64::from(countdown);
            ctx.r29 = STOP_SP;
            unsafe { osSetTimer_recomp(rdram_addr as *mut u8, &mut ctx as *mut _) };
        });
        run_to_idle();
    }

    fn stop(rdram: *mut u8, timer: u64) -> u64 {
        let mut ctx = ctx_zeroed();
        ctx.r4 = timer;
        ctx.r2 = 0x5555;
        unsafe { osStopTimer_recomp(rdram, &mut ctx as *mut _) };
        ctx.r2
    }

    /// #372: the host never links the guest `OSTimer`, so its `next`/`prev`
    /// words keep whatever the stack held -- here two display-list pointers.
    /// Stopping the elapsed one-shot must report -1 and write nothing, where
    /// the guest's own unlink would have stored through those stale links.
    #[test]
    fn os_stop_timer_on_an_elapsed_one_shot_returns_minus_one_and_writes_nothing() {
        with_executor(|exec| *exec = fn64_runtime::Executor::new());
        let mut rdram = test_rdram();
        let rdram_ptr = rdram.as_mut_ptr();
        let timer: u64 = 0xFFFF_FFFF_801F_9BA8;
        let mq_vram: u64 = 0xFFFF_FFFF_8006_2000;
        with_executor(|exec| exec.create_mesg_queue(RdramAddr::from_gpr(mq_vram), 4));
        put_word(rdram_ptr, timer, 0x8021_0DB0);
        put_word(rdram_ptr, timer + 4, 0x8021_0DC0);
        put_word(rdram_ptr, 0xFFFF_FFFF_8021_0DC0, 0xDF00_0000);
        arm_one_shot(rdram_ptr, timer, mq_vram, 100);
        advance_virtual_time(1000);
        with_executor(|exec| {
            assert_eq!(
                exec.recv_mesg(0, RdramAddr::from_gpr(mq_vram), false),
                RecvMesgOutcome::Delivered(0x77)
            );
        });
        let before = rdram.to_vec();
        assert_eq!(
            stop(rdram_ptr, timer),
            u64::MAX,
            "an elapsed one-shot is not active"
        );
        assert!(
            before.as_slice() == &rdram[..],
            "stopping an inactive timer must not write guest memory"
        );
    }

    #[test]
    fn os_stop_timer_on_a_pending_timer_returns_zero_and_cancels_it() {
        with_executor(|exec| *exec = fn64_runtime::Executor::new());
        let mut rdram = test_rdram();
        let rdram_ptr = rdram.as_mut_ptr();
        let timer: u64 = 0xFFFF_FFFF_8006_3000;
        let mq_vram: u64 = 0xFFFF_FFFF_8006_3100;
        let mq = RdramAddr::from_gpr(mq_vram);
        with_executor(|exec| exec.create_mesg_queue(mq, 4));
        arm_one_shot(rdram_ptr, timer, mq_vram, 100);
        assert_eq!(stop(rdram_ptr, timer), 0, "a pending timer is cancelled");
        advance_virtual_time(1000);
        with_executor(|exec| {
            assert_eq!(exec.recv_mesg(0, mq, false), RecvMesgOutcome::WouldBlock);
        });
        assert_eq!(
            stop(rdram_ptr, timer),
            u64::MAX,
            "a cancelled timer is not active"
        );
    }

    /// #390: host arm, expiry, then a guest `osSetTimer` links the same
    /// `OSTimer` into its own list. The host's stale handle must not answer -1
    /// for a timer the guest owns; the stop fails closed instead, whichever
    /// KSEG the caller names the timer through.
    #[test]
    fn os_stop_timer_refuses_a_timer_a_guest_os_set_timer_relinked() {
        let timer: u64 = 0xFFFF_FFFF_8006_5000;
        let list_head: u64 = 0xFFFF_FFFF_8006_5100;
        let mq_vram: u64 = 0xFFFF_FFFF_8006_5200;
        for stopped_as in [timer, timer | 0x2000_0000] {
            with_executor(|exec| *exec = fn64_runtime::Executor::new());
            let mut rdram = test_rdram();
            let rdram_ptr = rdram.as_mut_ptr();
            with_executor(|exec| exec.create_mesg_queue(RdramAddr::from_gpr(mq_vram), 4));
            arm_one_shot(rdram_ptr, timer, mq_vram, 100);
            advance_virtual_time(1000);
            for (at, link) in [
                (list_head, timer),
                (list_head + 4, timer),
                (timer, list_head),
                (timer + 4, list_head),
            ] {
                put_word(rdram_ptr, at, link as u32);
            }
            let rdram_addr = rdram_ptr as usize;
            spawn_test_thread(202, 1, move || {
                let mut ctx = ctx_zeroed();
                ctx.r4 = stopped_as;
                ctx.r31 = 0xFFFF_FFFF_8004_0000;
                unsafe { osStopTimer_recomp(rdram_addr as *mut u8, &mut ctx as *mut _) };
            });
            let report =
                crate::try_run_to_idle().expect_err("a guest-linked timer must fail closed");
            assert_eq!(report.export, "osStopTimer_recomp");
            assert!(
                report.message.contains("is linked into a guest timer list")
                    && report
                        .message
                        .contains(&format!("{:#010x}", stopped_as as u32))
                    && report.message.contains("ra 0x80040000"),
                "{report}"
            );
            assert_eq!(crate::teardown_and_reset_session().reclaimed_coroutines, 1);
        }
    }

    /// A self-link is an empty list head's shape, so stale self-linked words
    /// in a host timer's storage leave the host's answer standing.
    #[test]
    fn os_stop_timer_ignores_stale_self_links_on_a_host_timer() {
        for elapsed in [false, true] {
            with_executor(|exec| *exec = fn64_runtime::Executor::new());
            let mut rdram = test_rdram();
            let rdram_ptr = rdram.as_mut_ptr();
            let timer: u64 = 0xFFFF_FFFF_8006_6000;
            let mq_vram: u64 = 0xFFFF_FFFF_8006_6100;
            with_executor(|exec| exec.create_mesg_queue(RdramAddr::from_gpr(mq_vram), 4));
            put_word(rdram_ptr, timer, timer as u32);
            put_word(rdram_ptr, timer + 4, timer as u32);
            arm_one_shot(rdram_ptr, timer, mq_vram, 100);
            if elapsed {
                advance_virtual_time(1000);
            }
            let expected = if elapsed { u64::MAX } else { 0 };
            assert_eq!(stop(rdram_ptr, timer), expected, "elapsed={elapsed}");
        }
    }

    #[test]
    fn os_stop_timer_on_a_never_armed_unlinked_timer_returns_minus_one() {
        with_executor(|exec| *exec = fn64_runtime::Executor::new());
        let mut rdram = test_rdram();
        assert_eq!(stop(rdram.as_mut_ptr(), 0xFFFF_FFFF_8006_4000), u64::MAX);
    }
}
