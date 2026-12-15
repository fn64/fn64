//! Per-role probing: which structural recognizer(s), if any, resolved each
//! member of the fifteen-symbol WM-block catalog, without failing the whole
//! discovery on a single unresolved role.

use super::core::{
    unique_entry_match, unique_match, HostBindingDiscoveryError, HostBindingSymbol,
    WM_BLOCK_RUNTIME_HOST_SYMBOLS,
};
use super::io::{
    discover_recv_mesg, is_si_device_busy, overlay_recv_call_chains, overlay_recv_targets,
    SI_DEVICE_BUSY_WORDS,
};
use super::mesg::{
    is_create_mesg_queue, is_epi_start_dma, is_send_mesg, is_set_event_mesg,
    CREATE_MESG_QUEUE_WORDS, EPI_START_DMA_WORDS, SEND_MESG_WORDS, SET_EVENT_MESG_WORDS,
};
use super::sp_task::{
    is_sp_task_start_go, is_sp_task_yield, is_sp_task_yielded, unique_sp_task_load_match,
    SP_TASK_START_GO_MAX_WORDS, SP_TASK_YIELDED_MAX_WORDS, SP_TASK_YIELD_MAX_WORDS,
};
use super::thread::{
    is_get_thread_pri, is_set_thread_pri, is_start_thread, unique_create_thread_match,
    GET_THREAD_PRI_WORDS, SET_THREAD_PRI_WORDS, START_THREAD_WORDS,
};
use super::timer::{is_set_timer, SET_TIMER_WORDS};

/// Per-symbol outcome of running one recognizer independently of the chain.
///
/// [`discover_wm_block_runtime_host_bindings`] is a chain of `?`, so it aborts
/// at the first failing symbol and never evaluates the rest. Under that chain
/// "did not resolve" and "was never evaluated" are indistinguishable, which
/// has been misread as a score at least once. These variants keep them apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostBindingProbeOutcome {
    /// Exactly one structural match; the role resolves standalone.
    Resolved { vram: u32 },
    /// The recognizer ran and found nothing.
    Absent,
    /// The recognizer ran and found several candidates, so the role is
    /// ambiguous rather than missing.
    Ambiguous { candidates: Vec<u32> },
    /// The recognizer ran and failed for some other reason.
    Failed { detail: String },
    /// The recognizer was never run because it is only reachable through
    /// multi-stage call-chain logic whose earlier stage did not resolve. This
    /// is *not* evidence the role is absent.
    NotReached { needs: &'static str },
}

impl HostBindingProbeOutcome {
    /// Whether this role resolved. Only [`Self::Resolved`] counts; in
    /// particular [`Self::NotReached`] is not a failure, it is an absence of
    /// measurement, and must never be scored as either.
    pub fn is_resolved(&self) -> bool {
        matches!(self, Self::Resolved { .. })
    }

    /// Whether the recognizer actually ran, and so contributes a denominator.
    pub fn was_evaluated(&self) -> bool {
        !matches!(self, Self::NotReached { .. })
    }

    fn from_unique(result: Result<u32, HostBindingDiscoveryError>) -> Self {
        match result {
            Ok(vram) => Self::Resolved { vram },
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { candidates, .. })
                if candidates.is_empty() =>
            {
                Self::Absent
            }
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { candidates, .. }) => {
                Self::Ambiguous { candidates }
            }
            Err(error) => Self::Failed {
                detail: format!("{error:?}"),
            },
        }
    }
}

/// Run every host-binding recognizer independently and report the per-symbol
/// outcome.
///
/// This is a *measurement* surface: it reuses the recognizers verbatim and
/// changes none of them. Its only reason to exist is that the production entry
/// point short-circuits, which makes it unable to answer "how many roles does
/// this ROM resolve".
///
/// Thirteen roles run standalone. A resolved overlay chain, when available,
/// cross-checks the structural `osRecvMesg` result. The remaining two roles,
/// `osSpTaskStartGo` and `osSpTaskYield`, require helper addresses from
/// `osSpTaskLoad` and report [`HostBindingProbeOutcome::NotReached`] when it
/// cannot be resolved.
///
/// The returned vector is symbol-sorted and always contains every one of
/// [`WM_BLOCK_RUNTIME_HOST_SYMBOLS`].
pub fn probe_wm_block_runtime_host_bindings(
    words: &[u32],
    va_start: u32,
) -> Vec<(HostBindingSymbol, HostBindingProbeOutcome)> {
    probe_wm_block_runtime_host_bindings_with_sp_helpers(words, va_start).0
}

pub(super) fn probe_wm_block_runtime_host_bindings_with_sp_helpers(
    words: &[u32],
    va_start: u32,
) -> (
    Vec<(HostBindingSymbol, HostBindingProbeOutcome)>,
    Option<(u32, u32)>,
) {
    use HostBindingProbeOutcome as Outcome;
    use HostBindingSymbol as Symbol;

    if !va_start.is_multiple_of(4) {
        return (
            WM_BLOCK_RUNTIME_HOST_SYMBOLS
                .into_iter()
                .map(|symbol| {
                    (
                        symbol,
                        Outcome::Failed {
                            detail: format!("{:?}", HostBindingDiscoveryError::UnalignedImage),
                        },
                    )
                })
                .collect(),
            None,
        );
    }

    let unique = |width: usize, symbol: Symbol, predicate: &dyn Fn(&[u32]) -> bool| {
        Outcome::from_unique(unique_match(words, va_start, width, symbol, predicate))
    };
    let unique_entry = |width: usize, symbol: Symbol, predicate: &dyn Fn(&[u32]) -> bool| {
        Outcome::from_unique(unique_entry_match(
            words,
            va_start,
            width,
            symbol,
            |body, _| predicate(body),
        ))
    };

    // The seven overlay-loader roles that are single-window predicates.
    let create = unique_entry(
        CREATE_MESG_QUEUE_WORDS,
        Symbol::OsCreateMesgQueue,
        &is_create_mesg_queue,
    );
    // Width 26 so the 1997-era stack-spilling build (World Tour) fits; see the
    // matching call in `discover_wm_block_runtime_host_bindings`.
    let epi = unique_entry(
        EPI_START_DMA_WORDS,
        Symbol::OsEPiStartDma,
        &is_epi_start_dma,
    );
    let get_thread_pri = unique_entry(
        GET_THREAD_PRI_WORDS,
        Symbol::OsGetThreadPri,
        &is_get_thread_pri,
    );
    let send = unique_entry(SEND_MESG_WORDS, Symbol::OsSendMesg, &is_send_mesg);
    let set_event = unique_entry(
        SET_EVENT_MESG_WORDS,
        Symbol::OsSetEventMesg,
        &is_set_event_mesg,
    );
    let set_thread_pri = unique(
        SET_THREAD_PRI_WORDS,
        Symbol::OsSetThreadPri,
        &is_set_thread_pri,
    );
    let start_thread = unique_entry(START_THREAD_WORDS, Symbol::OsStartThread, &is_start_thread);

    // Roles with their own public entry point.
    let create_thread = Outcome::from_unique(unique_create_thread_match(words, va_start));
    let set_timer = unique_entry(SET_TIMER_WORDS, Symbol::OsSetTimer, &is_set_timer);
    let si_busy = unique(
        SI_DEVICE_BUSY_WORDS,
        Symbol::OsSiDeviceBusy,
        &is_si_device_busy,
    );

    // The RSP task group. Load and Yielded stand alone; StartGo and Yield are
    // matched against helper addresses proven together with Load.
    let (load, sp_helpers) = match unique_sp_task_load_match(words, va_start) {
        Ok((vram, helpers)) => (Outcome::Resolved { vram }, Some(helpers)),
        Err(error) => (Outcome::from_unique(Err(error)), None),
    };
    let task_yielded = Outcome::from_unique(unique_entry_match(
        words,
        va_start,
        SP_TASK_YIELDED_MAX_WORDS,
        Symbol::OsSpTaskYielded,
        |body, _| is_sp_task_yielded(body),
    ));
    let (start_go, task_yield) = match sp_helpers {
        Some((busy, set_status)) => (
            Outcome::from_unique(unique_entry_match(
                words,
                va_start,
                SP_TASK_START_GO_MAX_WORDS,
                Symbol::OsSpTaskStartGo,
                |candidate, _| is_sp_task_start_go(candidate, busy, set_status),
            )),
            Outcome::from_unique(unique_entry_match(
                words,
                va_start,
                SP_TASK_YIELD_MAX_WORDS,
                Symbol::OsSpTaskYield,
                |candidate, _| is_sp_task_yield(candidate, set_status),
            )),
        ),
        None => (
            Outcome::NotReached {
                needs: "osSpTaskLoad",
            },
            Outcome::NotReached {
                needs: "osSpTaskLoad",
            },
        ),
    };

    let chains = match (&create, &epi) {
        (Outcome::Resolved { vram: create_vram }, Outcome::Resolved { vram: epi_vram }) => {
            overlay_recv_call_chains(words, va_start, *create_vram, *epi_vram)
        }
        _ => Vec::new(),
    };
    let recv = match discover_recv_mesg(words, va_start, chains) {
        Err(HostBindingDiscoveryError::NonUniqueOverlayCallChain { candidates }) => {
            recv_probe_outcome(&overlay_recv_targets(&candidates))
        }
        result => Outcome::from_unique(result),
    };

    let mut outcomes = vec![
        (Symbol::OsCreateMesgQueue, create),
        (Symbol::OsCreateThread, create_thread),
        (Symbol::OsEPiStartDma, epi),
        (Symbol::OsGetThreadPri, get_thread_pri),
        (Symbol::OsRecvMesg, recv),
        (Symbol::OsSendMesg, send),
        (Symbol::OsSetEventMesg, set_event),
        (Symbol::OsSiDeviceBusy, si_busy),
        (Symbol::OsSetThreadPri, set_thread_pri),
        (Symbol::OsSetTimer, set_timer),
        (Symbol::OsSpTaskLoad, load),
        (Symbol::OsSpTaskStartGo, start_go),
        (Symbol::OsSpTaskYield, task_yield),
        (Symbol::OsSpTaskYielded, task_yielded),
        (Symbol::OsStartThread, start_thread),
    ];
    outcomes.sort_by_key(|(symbol, _)| *symbol);
    (outcomes, sp_helpers)
}

/// Probe the legacy overlay-chain evidence for external reference validation.
pub(super) fn probe_overlay_recv_mesg(
    words: &[u32],
    va_start: u32,
    create: u32,
    epi: u32,
) -> HostBindingProbeOutcome {
    recv_probe_outcome(&overlay_recv_targets(&overlay_recv_call_chains(
        words, va_start, create, epi,
    )))
}

fn recv_probe_outcome(targets: &[u32]) -> HostBindingProbeOutcome {
    match targets {
        [vram] => HostBindingProbeOutcome::Resolved { vram: *vram },
        [] => HostBindingProbeOutcome::Absent,
        several => HostBindingProbeOutcome::Ambiguous {
            candidates: several.to_vec(),
        },
    }
}
