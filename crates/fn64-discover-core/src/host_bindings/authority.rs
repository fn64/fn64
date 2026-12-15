//! Which kernel owns the scheduler: the host or the guest's own libultra.
//!
//! The host kernel replaces a set of routines that share one state: the
//! thread queues, the message queues, and the event table that posts onto
//! them. A routine of that set left to the guest runs its compiled code over
//! queues and threads the host owns, which no host model can follow (#370,
//! #375: a guest `osSendMesg` storing into a host-created queue). So the set
//! is bound whole or not at all, and anything short of whole selects the
//! guest kernel. Routines of the same state that discovery does not bind
//! ([`GuestOnlyKernelRoutine`]) are reported, not used: nearly every image
//! links `osJamMesg`, so its presence says nothing about whether the title
//! sends it to a host-owned queue. Routines outside the set (timers, `osStopThread`, thread
//! priorities) are optional: a title may not link them, and each has its own
//! admission rule.

use super::core::{HostBindingDiscoveryError, HostBindingSymbol};
use super::destroy_thread::guest_destroy_thread_present;
use super::io::guest_jam_mesg_present;

/// The routines a host kernel must own together.
pub const HOST_KERNEL_CORE: [HostBindingSymbol; 6] = [
    HostBindingSymbol::OsCreateThread,
    HostBindingSymbol::OsStartThread,
    HostBindingSymbol::OsCreateMesgQueue,
    HostBindingSymbol::OsSendMesg,
    HostBindingSymbol::OsRecvMesg,
    HostBindingSymbol::OsSetEventMesg,
];

/// A routine over the host kernel's state that discovery does not bind:
/// present in the image, it runs as guest code if the title calls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestOnlyKernelRoutine {
    /// A front-of-queue send (#338: 17 titles faulted inside a guest
    /// `osJamMesg` against a host-owned queue).
    OsJamMesg,
    /// Unlinks a thread from the guest's active-thread list, which the host
    /// kernel does not keep.
    OsDestroyThread,
}

/// The [`GuestOnlyKernelRoutine`]s whose structure appears in `words`.
pub fn guest_only_kernel_routines(words: &[u32]) -> Vec<GuestOnlyKernelRoutine> {
    [
        (
            GuestOnlyKernelRoutine::OsJamMesg,
            guest_jam_mesg_present as fn(&[u32]) -> bool,
        ),
        (
            GuestOnlyKernelRoutine::OsDestroyThread,
            guest_destroy_thread_present,
        ),
    ]
    .into_iter()
    .filter_map(|(routine, present)| present(words).then_some(routine))
    .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KernelAuthorityChoice {
    HostKernel,
    GuestKernel(GuestKernelReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestKernelReason {
    /// No routine of [`HOST_KERNEL_CORE`] is bound.
    NoKernelBindings,
    /// Some of [`HOST_KERNEL_CORE`] is bound and the rest is not.
    PartialKernel {
        bound: Vec<HostBindingSymbol>,
        unbound: Vec<HostBindingSymbol>,
    },
    /// More than one `osStopTimer` candidate beside a host `osSetTimer` (#372).
    AmbiguousStopTimer(HostBindingDiscoveryError),
}

/// Choose the kernel from the boot bindings. `stop_timer` is the error from
/// [`super::stop_timer_beside_host_set_timer`] when it asked for the guest
/// kernel.
pub fn choose_kernel_authority(
    bound: impl IntoIterator<Item = HostBindingSymbol>,
    stop_timer: Option<HostBindingDiscoveryError>,
) -> KernelAuthorityChoice {
    let bound: Vec<HostBindingSymbol> = bound.into_iter().collect();
    let (core_bound, core_unbound): (Vec<_>, Vec<_>) = HOST_KERNEL_CORE
        .into_iter()
        .partition(|symbol| bound.contains(symbol));
    if core_bound.is_empty() {
        return KernelAuthorityChoice::GuestKernel(GuestKernelReason::NoKernelBindings);
    }
    if !core_unbound.is_empty() {
        return KernelAuthorityChoice::GuestKernel(GuestKernelReason::PartialKernel {
            bound: core_bound,
            unbound: core_unbound,
        });
    }
    match stop_timer {
        Some(error) => {
            KernelAuthorityChoice::GuestKernel(GuestKernelReason::AmbiguousStopTimer(error))
        }
        None => KernelAuthorityChoice::HostKernel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HostBindingSymbol as S;

    const OPTIONAL: [HostBindingSymbol; 5] = [
        S::OsSetTimer,
        S::OsStopTimer,
        S::OsStopThread,
        S::OsSetThreadPri,
        S::OsGetThreadPri,
    ];

    #[test]
    fn the_whole_core_selects_the_host_kernel_with_or_without_optional_routines() {
        assert_eq!(
            choose_kernel_authority(HOST_KERNEL_CORE, None),
            KernelAuthorityChoice::HostKernel
        );
        assert_eq!(
            choose_kernel_authority(HOST_KERNEL_CORE.into_iter().chain(OPTIONAL), None),
            KernelAuthorityChoice::HostKernel
        );
    }

    /// One case per family: a thread, queue or event routine left to the
    /// guest beside a host kernel selects the guest kernel, and names it.
    #[test]
    fn any_core_routine_left_unbound_selects_the_guest_kernel() {
        for missing in HOST_KERNEL_CORE {
            let bound = HOST_KERNEL_CORE
                .into_iter()
                .chain(OPTIONAL)
                .filter(|&symbol| symbol != missing);
            let choice = choose_kernel_authority(bound, None);
            assert_eq!(
                choice,
                KernelAuthorityChoice::GuestKernel(GuestKernelReason::PartialKernel {
                    bound: HOST_KERNEL_CORE
                        .into_iter()
                        .filter(|&symbol| symbol != missing)
                        .collect(),
                    unbound: vec![missing],
                }),
                "{missing:?}"
            );
        }
    }

    #[test]
    fn optional_routines_alone_are_no_kernel() {
        assert_eq!(
            choose_kernel_authority(OPTIONAL, None),
            KernelAuthorityChoice::GuestKernel(GuestKernelReason::NoKernelBindings)
        );
        assert_eq!(
            choose_kernel_authority([], None),
            KernelAuthorityChoice::GuestKernel(GuestKernelReason::NoKernelBindings)
        );
    }

    #[test]
    fn an_ambiguous_stop_timer_selects_the_guest_kernel_only_beside_a_whole_core() {
        let ambiguous = HostBindingDiscoveryError::NonUniqueSemanticMatch {
            symbol: S::OsStopTimer,
            candidates: vec![0x8000_1000, 0x8000_2000],
        };
        assert_eq!(
            choose_kernel_authority(HOST_KERNEL_CORE, Some(ambiguous.clone())),
            KernelAuthorityChoice::GuestKernel(GuestKernelReason::AmbiguousStopTimer(
                ambiguous.clone()
            ))
        );
        assert!(matches!(
            choose_kernel_authority([S::OsCreateThread], Some(ambiguous)),
            KernelAuthorityChoice::GuestKernel(GuestKernelReason::PartialKernel { .. })
        ));
    }
}
