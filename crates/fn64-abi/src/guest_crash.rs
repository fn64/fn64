//! Panic boundary for every exported `extern "C"` entry point.
//!
//! Guest code runs on coroutine stacks with generated-C frames between each
//! shim and the host, so a Rust panic cannot unwind out of a shim: it aborts
//! the process at the shim's `extern "C"` frame. [`guest_boundary`] catches
//! the panic inside the shim, records a [`GuestCrashReport`], and parks the
//! calling coroutine with [`Yield::GuestCrashed`] so control never returns
//! into generated C. The executor then schedules nothing else, and the host
//! API reports the crash: the `try_*` functions return it as `Err`, and their
//! older non-`try` forms panic with it on the host thread, where unwinding is
//! sound. `teardown_and_reset_session` reclaims the parked stack and clears
//! the crash.

use std::any::Any;
use std::cell::RefCell;
use std::fmt;
use std::io::Write as _;
use std::panic::{catch_unwind, AssertUnwindSafe};

use fn64_runtime::{EmulatedInstant, ThreadId, Yield};

/// Why a session stopped: the first panic that reached an exported entry
/// point. Fields the crash site could not read safely are `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestCrashReport {
    /// The exported symbol whose body panicked.
    pub export: &'static str,
    pub message: String,
    /// `file:line:column`, when the host installed [`install_crash_panic_hook`].
    pub location: Option<String>,
    /// Captured by that hook; honors `RUST_BACKTRACE`.
    pub backtrace: Option<String>,
    pub guest_thread: Option<ThreadId>,
    /// Device-fabric time at the crash.
    pub device_time: Option<EmulatedInstant>,
    pub vi_field: Option<u32>,
}

impl fmt::Display for GuestCrashReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "guest crash in {}: {}", self.export, self.message)?;
        if let Some(location) = &self.location {
            write!(f, " at {location}")?;
        }
        let context = [
            self.guest_thread.map(|thread| format!("guest thread {thread}")),
            self.vi_field.map(|field| format!("VI field {field}")),
            self.device_time.map(|time| format!("device time {time}")),
        ];
        let context: Vec<String> = context.into_iter().flatten().collect();
        if !context.is_empty() {
            write!(f, " ({})", context.join(", "))?;
        }
        Ok(())
    }
}

impl std::error::Error for GuestCrashReport {}

struct PanicSite {
    location: Option<String>,
    backtrace: Option<String>,
}

thread_local! {
    static SESSION_CRASH: RefCell<Option<GuestCrashReport>> = const { RefCell::new(None) };
    static LAST_PANIC_SITE: RefCell<Option<PanicSite>> = const { RefCell::new(None) };
}

/// The crash that stopped this thread's session, if any.
pub fn session_crash() -> Option<GuestCrashReport> {
    SESSION_CRASH.with(|crash| crash.borrow().clone())
}

/// `Err` with the session's crash report once a guest crash has occurred.
pub(crate) fn ensure_running() -> Result<(), GuestCrashReport> {
    match session_crash() {
        Some(report) => Err(report),
        None => Ok(()),
    }
}

/// The non-`try` host API's loud form of a crashed session.
pub(crate) fn panic_on_crash<T>(result: Result<T, GuestCrashReport>) -> T {
    result.unwrap_or_else(|report| panic!("{report}"))
}

pub(crate) fn reset_for_session() {
    SESSION_CRASH.with(|crash| crash.borrow_mut().take());
    LAST_PANIC_SITE.with(|site| site.borrow_mut().take());
}

fn build_direct_report(export: &'static str, message: String) -> GuestCrashReport {
    let (device_time, vi_field) = crate::HOST
        .try_with(|host| {
            host.try_borrow()
                .ok()
                .map(|host| (host.device_fabric.now(), host.device_fabric.vi_field()))
        })
        .ok()
        .flatten()
        .map_or((None, None), |(time, field)| (Some(time), Some(field)));
    GuestCrashReport {
        export,
        message,
        location: None,
        backtrace: None,
        guest_thread: crate::ACTIVE_THREAD_ID
            .try_with(std::cell::Cell::get)
            .ok()
            .flatten(),
        device_time,
        vi_field,
    }
}

fn mark_executor_host_fault() {
    let _ = crate::EXECUTOR.try_with(|exec| {
        exec.with(|slot| {
            if let crate::ExecutorSlot::Active(exec) = slot {
                exec.mark_host_fault();
            }
        });
    });
}

fn latch_report(report: GuestCrashReport) -> GuestCrashReport {
    let mut latched = report.clone();
    let _ = SESSION_CRASH.try_with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            if let Some(existing) = slot.as_ref() {
                latched = existing.clone();
            } else {
                *slot = Some(report);
            }
        }
    });
    latched
}

/// Record a non-coroutine host-side fatal fault (such as a trapped WASM
/// extension event or a recoverable device/RDP error) into `SESSION_CRASH` so
/// no subsequent step or virtual-time advance can resume the guest.
pub(crate) fn record_session_fault(export: &'static str, message: String) {
    let _ = record_host_fault(export, message);
}

/// Record a host-side recoverable guest fault, freeze the executor against
/// further guest scheduling, log the report loudly to stderr, and return the
/// latched [`GuestCrashReport`] for propagation to `try_*` callers.
#[cold]
#[inline(never)]
pub(crate) fn record_host_fault(export: &'static str, message: String) -> GuestCrashReport {
    let report = build_direct_report(export, message);
    let _ = writeln!(std::io::stderr().lock(), "[fn64-abi] {report}");
    let latched = latch_report(report);
    #[cfg(feature = "recomp-rs")]
    crate::recompiled::clean_handoff::clear_all();
    mark_executor_host_fault();
    latched
}

/// Whether the current call is executing on a live guest coroutine stack.
pub(crate) fn in_guest_coroutine() -> bool {
    crate::ACTIVE_YIELDER
        .try_with(std::cell::Cell::get)
        .ok()
        .flatten()
        .is_some()
}

/// Raise a typed recoverable guest fault without panicking when running on a
/// guest coroutine stack.
///
/// Inside a guest coroutine (`ACTIVE_YIELDER` armed), callers must drop all
/// `RefCell` borrows (`HOST`, `EXECUTOR`, `MMIO`, `RENDER_BACKEND`,
/// `RAW_DPC_SESSION`) before calling this: it records [`GuestCrashReport`] and
/// suspends directly with [`Yield::GuestCrashed`] (zero Rust panic, zero
/// unwind). On the host thread without an active coroutine, it records the
/// fault and panics loudly so legacy host callers and unit tests still observe
/// the refusal.
#[cold]
#[inline(never)]
pub(crate) fn raise_guest_fault(export: &'static str, message: String) -> ! {
    if in_guest_coroutine() {
        {
            let report = build_direct_report(export, message);
            let _ = writeln!(std::io::stderr().lock(), "[fn64-abi] {report}");
            let _ = latch_report(report);
            #[cfg(feature = "recomp-rs")]
            crate::recompiled::clean_handoff::clear_all();
        }
        park_crashed_coroutine()
    }
    let report = record_host_fault(export, message);
    panic!("{report}")
}

/// Park an active guest coroutine on an already-recorded fault, or return it
/// as `Err(report)` when executing on the host thread (`try_*` callers).
#[cold]
#[inline(never)]
pub(crate) fn park_or_return_fault(report: GuestCrashReport) -> Result<(), GuestCrashReport> {
    if in_guest_coroutine() {
        drop(report);
        park_crashed_coroutine()
    }
    Err(report)
}

/// Record a fault and either park the active guest coroutine cleanly (when on
/// a coroutine stack) or return `GuestCrashReport` to the host-thread caller.
#[cold]
#[inline(never)]
pub(crate) fn raise_or_return_fault(export: &'static str, message: String) -> GuestCrashReport {
    if in_guest_coroutine() {
        raise_guest_fault(export, message)
    }
    record_host_fault(export, message)
}

/// Record panic locations and backtraces for [`GuestCrashReport`]. Opt-in:
/// a host that owns its own panic hook (corpus-reel exits from inside its
/// hook) keeps full control. The previous hook still runs after recording.
pub fn install_crash_panic_hook() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let site = PanicSite {
                location: info.location().map(ToString::to_string),
                backtrace: Some(std::backtrace::Backtrace::capture())
                    .filter(|trace| trace.status() == std::backtrace::BacktraceStatus::Captured)
                    .map(|trace| trace.to_string()),
            };
            let _ = LAST_PANIC_SITE.try_with(|slot| {
                if let Ok(mut slot) = slot.try_borrow_mut() {
                    *slot = Some(site);
                }
            });
            previous(info);
        }));
    });
}

/// Run an exported entry point's body, converting a panic into a parked,
/// reported guest crash instead of a process abort.
#[inline(always)]
pub(crate) fn guest_boundary<R>(export: &'static str, body: impl FnOnce() -> R) -> R {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(payload) => {
            if fn64_runtime::is_coroutine_forced_unwind() {
                std::panic::resume_unwind(payload);
            }
            crash(export, payload)
        }
    }
}

#[cold]
#[inline(never)]
fn crash(export: &'static str, payload: Box<dyn Any + Send>) -> ! {
    // Everything this frame owns is dropped before the suspend below: a
    // parked stack is reclaimed with `force_reset`, which runs no destructors.
    {
        let report = build_report(export, &*payload);
        drop(payload);
        let _ = writeln!(std::io::stderr().lock(), "[fn64-abi] {report}");
        let _ = SESSION_CRASH.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                if slot.is_none() {
                    *slot = Some(report);
                }
            }
        });
        #[cfg(feature = "recomp-rs")]
        crate::recompiled::clean_handoff::clear_all();
    }
    park_crashed_coroutine()
}

fn build_report(export: &'static str, payload: &(dyn Any + Send)) -> GuestCrashReport {
    let message = payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "<non-string panic payload>".to_owned());
    let site = LAST_PANIC_SITE
        .try_with(|slot| slot.try_borrow_mut().ok().and_then(|mut slot| slot.take()))
        .ok()
        .flatten();
    let (device_time, vi_field) = crate::HOST
        .try_with(|host| {
            host.try_borrow()
                .ok()
                .map(|host| (host.device_fabric.now(), host.device_fabric.vi_field()))
        })
        .ok()
        .flatten()
        .map_or((None, None), |(time, field)| (Some(time), Some(field)));
    GuestCrashReport {
        export,
        message,
        location: site.as_ref().and_then(|site| site.location.clone()),
        backtrace: site.and_then(|site| site.backtrace),
        guest_thread: crate::ACTIVE_THREAD_ID
            .try_with(std::cell::Cell::get)
            .ok()
            .flatten(),
        device_time,
        vi_field,
    }
}

/// Suspend the calling coroutine with [`Yield::GuestCrashed`]. The executor
/// never resumes it. With no active coroutine (an entry point called straight
/// from the host thread) there is no stack to park and no safe frame to
/// return into, so the process aborts after the report was written.
fn park_crashed_coroutine() -> ! {
    if let Ok(Some(yielder)) = crate::ACTIVE_YIELDER.try_with(std::cell::Cell::get) {
        // Safety: `ACTIVE_YIELDER` is non-None only for the dynamic extent of
        // the installing `with_active_yielder`, on this thread, and this code
        // runs on that coroutine's stack.
        let yielder = unsafe { &*yielder };
        let _ = yielder.suspend(Yield::GuestCrashed);
    }
    std::process::abort()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use std::cell::Cell;

    thread_local! {
        static BYSTANDER_RUNS: Cell<u32> = const { Cell::new(0) };
    }

    extern "C" fn crashing_entry(_rdram: *mut u8, _ctx: *mut RecompContext) {
        do_break(0x8000_1234);
        unreachable!("a crashed guest thread is never resumed");
    }

    extern "C" fn bystander_entry(_rdram: *mut u8, _ctx: *mut RecompContext) {
        BYSTANDER_RUNS.with(|runs| runs.set(runs.get() + 1));
    }

    fn boot(rdram: &mut [u8], entry: RecompFunc, id: ThreadId, priority: i32) {
        unsafe { boot_thread0(rdram.as_mut_ptr(), rdram.len(), entry, id, priority) };
    }

    #[test]
    fn a_panicking_export_inside_a_guest_thread_poisons_the_session_instead_of_aborting() {
        install_crash_panic_hook();
        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
        boot(&mut rdram, crashing_entry, 1, 10);
        boot(&mut rdram, bystander_entry, 2, 5);

        let report = try_run_to_idle().expect_err("do_break must crash the session");
        assert_eq!(report.export, "do_break");
        assert!(
            report.message.starts_with("do_break: recompiled MIPS `break`"),
            "{report}"
        );
        assert!(
            report
                .location
                .as_deref()
                .is_some_and(|at| at.contains("dispatch.rs")),
            "{report:?}"
        );
        assert_eq!(report.guest_thread, Some(1));
        assert!(report.device_time.is_some() && report.vi_field.is_some(), "{report:?}");
        assert_eq!(BYSTANDER_RUNS.with(Cell::get), 0, "no guest code runs after a crash");
        assert_eq!(session_crash().as_ref(), Some(&report));

        assert_eq!(try_run_one_step(), Err(report.clone()));
        assert_eq!(try_advance_virtual_time(sim_time() + 1_000), Err(report.clone()));
        assert_eq!(try_resume_held_controller_time_target(), Err(report.clone()));
        assert_eq!(
            try_inject_external_event(ExternalEvent::OsEvent(0)),
            Err(report.clone())
        );
        let booted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            boot(&mut rdram, bystander_entry, 3, 5)
        }))
        .expect_err("booting into a crashed session must trap");
        let booted = booted.downcast_ref::<String>().expect("formatted refusal");
        assert!(booted.contains("guest thread 1 crashed this session"), "{booted}");
        let refused = std::panic::catch_unwind(run_one_step).expect_err("run_one_step must refuse");
        let refused = refused
            .downcast_ref::<String>()
            .expect("the refusal carries the report");
        assert!(refused.starts_with("guest crash in do_break: "), "{refused}");

        let summary = teardown_and_reset_session();
        assert_eq!(summary.threads, 2);
        assert_eq!(summary.reclaimed_coroutines, 1);
        assert_eq!(session_crash(), None);

        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
        boot(&mut rdram, bystander_entry, 2, 5);
        assert_eq!(try_run_to_idle(), Ok(()));
        assert_eq!(BYSTANDER_RUNS.with(Cell::get), 1, "the next session runs normally");
        teardown_and_reset_session();
    }

    #[test]
    fn the_report_names_the_export_its_thread_and_the_device_instant() {
        let report = GuestCrashReport {
            export: "osPiStartDma_recomp",
            message: "no ROM installed".to_owned(),
            location: Some("src/pi/timing.rs:10:5".to_owned()),
            backtrace: None,
            guest_thread: Some(3),
            device_time: Some(EmulatedInstant::new(4_096)),
            vi_field: Some(7),
        };
        assert_eq!(
            report.to_string(),
            "guest crash in osPiStartDma_recomp: no ROM installed at src/pi/timing.rs:10:5 \
             (guest thread 3, VI field 7, device time 4096)"
        );
    }

    #[test]
    fn a_host_thread_report_still_names_the_device_instant() {
        let report = GuestCrashReport {
            export: "get_function",
            message: "unmapped".to_owned(),
            location: None,
            backtrace: None,
            guest_thread: None,
            device_time: Some(EmulatedInstant::new(9)),
            vi_field: Some(2),
        };
        assert_eq!(
            report.to_string(),
            "guest crash in get_function: unmapped (VI field 2, device time 9)"
        );
    }
}
