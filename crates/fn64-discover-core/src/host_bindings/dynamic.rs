//! Post-DMA / post-decompression dynamic host-binding recognition for newly
//! installed RDRAM code generations.
//!
//! Compressed-code titles (such as Yaz0-bootstrapped titles whose 1 MiB IPL3
//! boot bank holds only the loader and core OS primitives while `osSpTask*` or
//! other libultra routines live in a decompressed `"code"` segment) install new
//! executable generations into RDRAM after boot. This module runs the existing
//! structural recognizers over a newly installed code image without per-game
//! address tables or silent fallback heuristics:
//!
//! - Every uniquely matched role is returned with:
//!   - `backing_words`: the recognized primary routine body starting at `vram`,
//!     trimmed to its epilogue (`jr $ra` + delay slot) within the recognizer's
//!     maximum window so adjacent routines or trailing data do not falsely
//!     overlap the binding.
//!   - `auxiliary_backing`: any secondary in-generation code spans inspected
//!     outside the primary body (such as the raw EPI callee validated by
//!     `osEPiReadIo` / `osEPiWriteIo`).
//!   - `depends_on_bindings`: sorted, deduplicated anchor binding addresses
//!     whose proof this match relied on (`osSpTaskLoad` for
//!     `osSpTaskStartGo`/`osSpTaskYield`, `osEPiWriteIo`/`osEPiReadIo` for
//!     command-issuing FlashRAM routines, and `osCreateMesgQueue`/
//!     `osEPiStartDma` when `osRecvMesg` relied on the overlay call-chain
//!     anchor, every host `osSetTimer` for `osStopTimer`), enabling transitive eviction if an anchor is overwritten.
//! - Ambiguous matches (2+ candidates) are never guessed; they are reported in
//!   `DynamicHostBindingRecognition::ambiguities` and left unbound.
//! - Address collisions (two distinct symbols claiming the same address, either
//!   within the new generation or against `already_bound`) are reported in
//!   `DynamicHostBindingRecognition::conflicts` and excluded from `bindings`.
//! - Cross-generation asymmetry: `osSpTaskStartGo` and `osSpTaskYield` require
//!   `osSpTaskLoad` in the same scanned generation because their recognizers
//!   extract `__osSpDeviceBusy` and `__osSpSetStatus` helper targets directly
//!   from the scanned `osSpTaskLoad` body; by contrast `osRecvMesg` and
//!   FlashRAM command routines can anchor against already-bound earlier
//!   generations.

use std::collections::{BTreeMap, BTreeSet};

use super::core::{
    get_thread_pri_running_thread_global, imm, is_addiu, is_jr_ra, HostBinding,
    HostBindingDiscoveryError, HostBindingSymbol,
};
use super::flash::{
    probe_flash_host_bindings, probe_programmed_io_host_bindings, FLASH_ALL_ERASE_WINDOW_WORDS,
    FLASH_CLEAR_STATUS_WINDOW_WORDS, FLASH_INIT_WINDOW_WORDS, FLASH_MAX_PRE_FRAME_WORDS,
    FLASH_READ_ARRAY_WINDOW_WORDS, FLASH_READ_ID_WINDOW_WORDS, FLASH_READ_STATUS_WINDOW_WORDS,
    FLASH_SECTOR_ERASE_WINDOW_WORDS, FLASH_WRITE_ARRAY_WINDOW_WORDS,
    FLASH_WRITE_BUFFER_WINDOW_WORDS, PROGRAMMED_IO_WINDOW_WORDS,
};
use super::io::{
    discover_pi_start_dma_host_binding, discover_recv_mesg, discover_recv_mesg_host_binding,
    discover_stop_thread_host_binding, discover_stop_timer_host_binding, overlay_recv_call_chains,
    overlay_recv_targets, DRIVE_ROM_INIT_WORDS, SI_DEVICE_BUSY_WORDS,
};
use super::mesg::{
    CREATE_MESG_QUEUE_WORDS, EPI_START_DMA_WORDS, PI_START_DMA_WORDS, RECV_MESG_WORDS,
    SEND_MESG_WORDS, SET_EVENT_MESG_WORDS,
};
use super::probe::{probe_wm_block_runtime_host_bindings, HostBindingProbeOutcome};
use super::sp_task::{
    SP_TASK_LOAD_MAX_WORDS, SP_TASK_START_GO_MAX_WORDS, SP_TASK_YIELDED_MAX_WORDS,
    SP_TASK_YIELD_MAX_WORDS,
};
use super::thread::{
    create_thread_matched_word_count, set_thread_pri_global, CREATE_THREAD_MAX_WORDS,
    GET_THREAD_PRI_WORDS, SET_THREAD_PRI_WORDS, START_THREAD_WORDS, STOP_THREAD_WORDS,
};
use super::timer::{SET_TIMER_WORDS, STOP_TIMER_WORDS};

/// Read-only view of one newly installed RDRAM code generation together with
/// the host bindings already active across earlier generations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicCodeGenerationImage<'a> {
    /// Four-byte-aligned base virtual address of `words[0]`.
    pub va_start: u32,
    /// Big-endian MIPS instruction words of the newly installed generation.
    pub words: &'a [u32],
    /// Host bindings already active before this scan (boot bank + earlier
    /// dynamic generations). Supplies cross-generation anchors and conflict
    /// checks; never mutates existing bindings.
    pub already_bound: &'a [HostBinding],
}

/// One contiguous virtual word span inside the scanned generation that a
/// recognizer inspected outside a routine's primary body (for example the raw
/// EPI callee inspected by `osEPiReadIo` / `osEPiWriteIo`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DynamicBackingSpan {
    pub vram: u32,
    pub words: u32,
}

/// One structurally recognized host binding inside a newly installed code
/// generation, paired with its primary routine-body span, any auxiliary
/// inspected spans, and any anchor binding addresses its proof relied on.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DynamicRecognizedHostBinding {
    pub symbol: HostBindingSymbol,
    pub vram: u32,
    /// Number of 32-bit words starting at `vram` covering the recognized
    /// primary routine body (trimmed to the routine epilogue within the
    /// recognizer's maximum window, always `>= 1`).
    pub backing_words: u32,
    /// Additional in-generation word spans inspected to prove this binding
    /// (for example the raw EPI callee for `osEPiReadIo`/`osEPiWriteIo`).
    pub auxiliary_backing: Vec<DynamicBackingSpan>,
    /// Sorted, deduplicated VRAM addresses of anchor host bindings (static or
    /// dynamic) whose identity this recognition depended on.
    pub depends_on_bindings: Vec<u32>,
}

/// Explicit record of a role that matched two or more structural candidates in
/// a newly installed generation and was deliberately left unbound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicHostBindingAmbiguity {
    pub symbol: HostBindingSymbol,
    pub candidates: Vec<u32>,
}

/// Explicit conflict where two distinct host-binding roles claim the same
/// virtual address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DynamicHostBindingConflict {
    pub vram: u32,
    pub existing: HostBindingSymbol,
    pub conflicting: HostBindingSymbol,
}

/// Deterministic outcome of scanning one newly installed code generation for
/// libultra host bindings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DynamicHostBindingRecognition {
    /// Newly recognized bindings (excluding exact `(vram, symbol)` pairs
    /// already present in `already_bound`), sorted by `(vram, symbol)`.
    pub bindings: Vec<DynamicRecognizedHostBinding>,
    /// Roles with 2+ structural matches in this generation (never guessed).
    pub ambiguities: Vec<DynamicHostBindingAmbiguity>,
    /// Address conflicts detected against `already_bound` or between two newly
    /// recognized roles; conflicting addresses are excluded from `bindings`.
    pub conflicts: Vec<DynamicHostBindingConflict>,
    /// The running-thread global (`__osRunningThread`) that this generation's
    /// newly bound `osGetThreadPri` / `osSetThreadPri` read, as a guest VA.
    /// `None` when neither role is newly bound here.
    pub running_thread_global: Option<u32>,
}

/// Maximum number of 32-bit instruction words inspected by the structural
/// recognizer for `symbol`.
pub const fn host_binding_recognizer_window_words(symbol: HostBindingSymbol) -> usize {
    match symbol {
        HostBindingSymbol::OsCreateMesgQueue => CREATE_MESG_QUEUE_WORDS,
        HostBindingSymbol::OsCreateThread => CREATE_THREAD_MAX_WORDS,
        HostBindingSymbol::OsDriveRomInit => DRIVE_ROM_INIT_WORDS,
        HostBindingSymbol::OsEPiStartDma => EPI_START_DMA_WORDS,
        HostBindingSymbol::OsGetThreadPri => GET_THREAD_PRI_WORDS,
        HostBindingSymbol::OsRecvMesg => RECV_MESG_WORDS,
        HostBindingSymbol::OsSendMesg => SEND_MESG_WORDS,
        HostBindingSymbol::OsSetEventMesg => SET_EVENT_MESG_WORDS,
        HostBindingSymbol::OsSiDeviceBusy => SI_DEVICE_BUSY_WORDS,
        HostBindingSymbol::OsSetThreadPri => SET_THREAD_PRI_WORDS,
        HostBindingSymbol::OsSetTimer => SET_TIMER_WORDS,
        HostBindingSymbol::OsSpTaskLoad => SP_TASK_LOAD_MAX_WORDS,
        HostBindingSymbol::OsSpTaskStartGo => SP_TASK_START_GO_MAX_WORDS,
        HostBindingSymbol::OsSpTaskYield => SP_TASK_YIELD_MAX_WORDS,
        HostBindingSymbol::OsSpTaskYielded => SP_TASK_YIELDED_MAX_WORDS,
        HostBindingSymbol::OsStartThread => START_THREAD_WORDS,
        HostBindingSymbol::OsEPiWriteIo | HostBindingSymbol::OsEPiReadIo => {
            PROGRAMMED_IO_WINDOW_WORDS
        }
        HostBindingSymbol::OsFlashInit => FLASH_INIT_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS,
        HostBindingSymbol::OsFlashReadId => FLASH_READ_ID_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS,
        HostBindingSymbol::OsFlashReadStatus => {
            FLASH_READ_STATUS_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS
        }
        HostBindingSymbol::OsFlashClearStatus => {
            FLASH_CLEAR_STATUS_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS
        }
        HostBindingSymbol::OsFlashAllErase => {
            FLASH_ALL_ERASE_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS
        }
        HostBindingSymbol::OsFlashSectorErase => {
            FLASH_SECTOR_ERASE_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS
        }
        HostBindingSymbol::OsFlashWriteBuffer => {
            FLASH_WRITE_BUFFER_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS
        }
        HostBindingSymbol::OsFlashWriteArray => {
            FLASH_WRITE_ARRAY_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS
        }
        HostBindingSymbol::OsFlashReadArray => {
            FLASH_READ_ARRAY_WINDOW_WORDS + FLASH_MAX_PRE_FRAME_WORDS
        }
        HostBindingSymbol::OsPiStartDma => PI_START_DMA_WORDS,
        HostBindingSymbol::OsStopThread => STOP_THREAD_WORDS,
        HostBindingSymbol::OsStopTimer => STOP_TIMER_WORDS,
    }
}

/// Trim a recognizer's maximum window to the actual matched routine body so
/// bytes belonging to subsequent routines or trailing `.data` are not folded
/// into the binding's invalidation span.
fn trimmed_body_words(window: &[u32], vram: u32, symbol: HostBindingSymbol) -> usize {
    if window.is_empty() {
        return 1;
    }
    let first_return_end = || {
        window
            .iter()
            .position(|&word| is_jr_ra(word))
            .map(|idx| (idx + 2).min(window.len()))
    };
    let matching_frame_return_end = || {
        let first = window[0];
        let frame = imm(first);
        if frame < 0 && is_addiu(first, 29, 29, frame) {
            (1..window.len().saturating_sub(1))
                .find(|&idx| is_jr_ra(window[idx]) && is_addiu(window[idx + 1], 29, 29, -frame))
                .map(|idx| idx + 2)
        } else {
            None
        }
    };

    let trimmed = match symbol {
        // `osCreateThread` can forward-branch past an early `jr $ra`, so its
        // dynamic invalidation span must cover the full CFG path through the
        // matched return and its delay slot.
        HostBindingSymbol::OsCreateThread => {
            create_thread_matched_word_count(window).unwrap_or(window.len())
        }
        // Recognizers whose predicates stop at the first `jr $ra` + delay slot.
        HostBindingSymbol::OsCreateMesgQueue
        | HostBindingSymbol::OsGetThreadPri
        | HostBindingSymbol::OsSiDeviceBusy
        | HostBindingSymbol::OsSpTaskLoad
        | HostBindingSymbol::OsSpTaskStartGo
        | HostBindingSymbol::OsSpTaskYield
        | HostBindingSymbol::OsSpTaskYielded
        | HostBindingSymbol::OsStartThread
        | HostBindingSymbol::OsStopThread
        | HostBindingSymbol::OsStopTimer
        | HostBindingSymbol::OsFlashInit
        | HostBindingSymbol::OsFlashReadId
        | HostBindingSymbol::OsFlashReadStatus
        | HostBindingSymbol::OsFlashClearStatus
        | HostBindingSymbol::OsFlashAllErase
        | HostBindingSymbol::OsFlashSectorErase
        | HostBindingSymbol::OsFlashWriteBuffer
        | HostBindingSymbol::OsFlashWriteArray
        | HostBindingSymbol::OsFlashReadArray => first_return_end().unwrap_or(window.len()),
        // Programmed-IO wrappers require an explicit frame teardown in the
        // `jr $ra` delay slot.
        HostBindingSymbol::OsEPiWriteIo | HostBindingSymbol::OsEPiReadIo => {
            matching_frame_return_end()
                .or_else(first_return_end)
                .unwrap_or(window.len())
        }
        HostBindingSymbol::OsPiStartDma if super::core::op(window[0]) == 0x0f => {
            super::mesg::pi_start_dma_body_words(window, vram).unwrap_or(window.len())
        }
        // Recognizers that may inspect past an early return: trim only at a
        // matching stack-frame teardown `jr $ra; addiu $sp, $sp, +frame`,
        // otherwise retain the bounded window.
        HostBindingSymbol::OsEPiStartDma
        | HostBindingSymbol::OsPiStartDma
        | HostBindingSymbol::OsRecvMesg
        | HostBindingSymbol::OsSendMesg
        | HostBindingSymbol::OsSetEventMesg
        | HostBindingSymbol::OsSetThreadPri
        | HostBindingSymbol::OsSetTimer => matching_frame_return_end().unwrap_or(window.len()),
        // Drive-ROM init checks only its 20-word guard/base prefix.
        HostBindingSymbol::OsDriveRomInit => window.len(),
    };
    trimmed.max(1).min(window.len())
}

fn backing_words_for_match(
    words: &[u32],
    va_start: u32,
    vram: u32,
    symbol: HostBindingSymbol,
) -> u32 {
    let offset_bytes = vram
        .checked_sub(va_start)
        .expect("recognized vram lies inside scanned image");
    assert!(
        offset_bytes.is_multiple_of(4),
        "recognized vram {vram:#010x} is not word-aligned relative to {va_start:#010x}"
    );
    let start_index = (offset_bytes / 4) as usize;
    let remaining = words
        .len()
        .checked_sub(start_index)
        .expect("recognized word index lies inside scanned image");
    assert!(
        remaining > 0,
        "recognized vram {vram:#010x} has zero remaining words"
    );
    let window_len = host_binding_recognizer_window_words(symbol)
        .min(remaining)
        .max(1);
    let window = &words[start_index..start_index + window_len];
    let body_words = trimmed_body_words(window, vram, symbol);
    u32::try_from(body_words).expect("recognizer body width fits in u32")
}

struct RawDynamicMatch {
    symbol: HostBindingSymbol,
    vram: u32,
    auxiliary_backing: Vec<DynamicBackingSpan>,
    depends_on_bindings: Vec<u32>,
}

/// A copy of the image with the entry word of every already-bound routine
/// inside it cleared, or `None` when none lies inside. A scanned span can hold
/// an earlier generation's routine (the boot loader's libultra next to the
/// game's copy, say); that routine is already accounted for, so it must not
/// count as a second candidate for its role, which would leave the new copy,
/// and every probe that depends on it, ambiguous.
fn mask_bound_entries(
    image: &DynamicCodeGenerationImage<'_>,
    va_end: u32,
    existing_by_vram: &BTreeMap<u32, HostBindingSymbol>,
) -> Option<Vec<u32>> {
    let mut inside = existing_by_vram
        .range(image.va_start..va_end)
        .map(|(&vram, _)| ((vram - image.va_start) / 4) as usize)
        .peekable();
    inside.peek()?;
    let mut words = image.words.to_vec();
    for index in inside {
        // Through the frame setup: a routine with pre-frame instructions
        // would otherwise still match one word past its masked entry.
        let is_frame_setup = |word: u32| word >> 16 == 0x27bd && word & 0x8000 != 0;
        let frame = image.words[index..]
            .iter()
            .take(FLASH_MAX_PRE_FRAME_WORDS + 1)
            .position(|&word| is_frame_setup(word))
            .unwrap_or(0);
        words[index..=index + frame].fill(0);
    }
    Some(words)
}

/// The roles a role's probe anchors on inside the same generation.
fn anchor_symbols(symbol: HostBindingSymbol) -> &'static [HostBindingSymbol] {
    use HostBindingSymbol as S;
    match symbol {
        S::OsSpTaskStartGo | S::OsSpTaskYield => &[S::OsSpTaskLoad],
        S::OsRecvMesg => &[S::OsCreateMesgQueue, S::OsEPiStartDma],
        S::OsFlashAllErase
        | S::OsFlashClearStatus
        | S::OsFlashReadArray
        | S::OsFlashReadId
        | S::OsFlashReadStatus
        | S::OsFlashSectorErase
        | S::OsFlashWriteArray
        | S::OsFlashWriteBuffer => &[S::OsEPiReadIo, S::OsEPiWriteIo],
        _ => &[],
    }
}

type ProbedGeneration = (
    Vec<RawDynamicMatch>,
    BTreeMap<HostBindingSymbol, Vec<u32>>,
);

/// Steps 1-5 of [`recognize_dynamic_code_generation_host_bindings`]: every
/// structural probe over one generation's words.
fn probe_generation(
    words: &[u32],
    va_start: u32,
    va_end: u32,
    existing_by_symbol: &BTreeMap<HostBindingSymbol, Vec<u32>>,
    recv_call_chains: bool,
) -> Result<ProbedGeneration, HostBindingDiscoveryError> {
    let mut raw_matches: Vec<RawDynamicMatch> = Vec::new();
    let mut ambiguities_by_symbol: BTreeMap<HostBindingSymbol, Vec<u32>> = BTreeMap::new();

    // 1. Standard 15-symbol WM block runtime catalog.
    let wm_outcomes = probe_wm_block_runtime_host_bindings(words, va_start);
    let mut recv_resolved = false;
    let mut recv_ambiguous = false;
    let mut local_create = None;
    let mut local_epi = None;
    let mut local_sp_task_load = None;
    for &(symbol, ref outcome) in &wm_outcomes {
        if symbol == HostBindingSymbol::OsSpTaskLoad {
            if let HostBindingProbeOutcome::Resolved { vram } = outcome {
                local_sp_task_load = Some(*vram);
            }
        }
    }
    for (symbol, outcome) in wm_outcomes {
        match outcome {
            HostBindingProbeOutcome::Resolved { vram } => {
                if symbol == HostBindingSymbol::OsRecvMesg {
                    recv_resolved = true;
                }
                if symbol == HostBindingSymbol::OsCreateMesgQueue {
                    local_create = Some(vram);
                }
                if symbol == HostBindingSymbol::OsEPiStartDma {
                    local_epi = Some(vram);
                }
                let mut depends_on_bindings = Vec::new();
                if matches!(
                    symbol,
                    HostBindingSymbol::OsSpTaskStartGo | HostBindingSymbol::OsSpTaskYield
                ) {
                    if let Some(load_vram) = local_sp_task_load {
                        depends_on_bindings.push(load_vram);
                    }
                }
                raw_matches.push(RawDynamicMatch {
                    symbol,
                    vram,
                    auxiliary_backing: Vec::new(),
                    depends_on_bindings,
                });
            }
            HostBindingProbeOutcome::Ambiguous { mut candidates } => {
                if symbol == HostBindingSymbol::OsRecvMesg {
                    recv_ambiguous = true;
                }
                candidates.sort_unstable();
                candidates.dedup();
                ambiguities_by_symbol.insert(symbol, candidates);
            }
            HostBindingProbeOutcome::Absent => {}
            HostBindingProbeOutcome::NotReached { .. } => {
                // `osSpTaskStartGo` and `osSpTaskYield` require `osSpTaskLoad`
                // in the same scanned generation to extract helper targets.
            }
            HostBindingProbeOutcome::Failed { detail } => {
                return Err(HostBindingDiscoveryError::ProbeFailed { symbol, detail });
            }
        }
    }

    // Cross-generation overlay call-chain fallback for `osRecvMesg` when
    // `osCreateMesgQueue` and `osEPiStartDma` live in an earlier generation
    // (such as the boot bank) and the new generation calls them.
    if recv_call_chains && !recv_resolved && !recv_ambiguous {
        let create_vram = local_create.or_else(|| {
            existing_by_symbol
                .get(&HostBindingSymbol::OsCreateMesgQueue)
                .and_then(|vrams| (vrams.len() == 1).then_some(vrams[0]))
        });
        let epi_vram = local_epi.or_else(|| {
            existing_by_symbol
                .get(&HostBindingSymbol::OsEPiStartDma)
                .and_then(|vrams| (vrams.len() == 1).then_some(vrams[0]))
        });
        if let (Some(create_vram), Some(epi_vram)) = (create_vram, epi_vram) {
            let chains =
                overlay_recv_call_chains(words, va_start, create_vram, epi_vram);
            if !chains.is_empty() {
                match discover_recv_mesg(words, va_start, chains) {
                    Ok(vram) if vram >= va_start && vram < va_end => {
                        let mut deps = vec![create_vram, epi_vram];
                        deps.sort_unstable();
                        deps.dedup();
                        raw_matches.push(RawDynamicMatch {
                            symbol: HostBindingSymbol::OsRecvMesg,
                            vram,
                            auxiliary_backing: Vec::new(),
                            depends_on_bindings: deps,
                        });
                    }
                    Ok(_outside_this_generation) => {
                        // A call chain inside this generation calling an
                        // `osRecvMesg` that resides in another generation (e.g.
                        // the boot bank) is not a new binding in this image.
                    }
                    Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                        symbol,
                        mut candidates,
                    }) if candidates.len() > 1 => {
                        candidates.sort_unstable();
                        candidates.dedup();
                        ambiguities_by_symbol.insert(symbol, candidates);
                    }
                    Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                        candidates, ..
                    }) if candidates.is_empty() => {}
                    Err(HostBindingDiscoveryError::NonUniqueOverlayCallChain { candidates }) => {
                        let targets = overlay_recv_targets(&candidates);
                        if targets.len() > 1 {
                            ambiguities_by_symbol.insert(HostBindingSymbol::OsRecvMesg, targets);
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }

    // 2. Optional `osStopThread`.
    match discover_stop_thread_host_binding(words, va_start) {
        Ok(Some(binding)) => raw_matches.push(RawDynamicMatch {
            symbol: binding.symbol,
            vram: binding.vram,
            auxiliary_backing: Vec::new(),
            depends_on_bindings: Vec::new(),
        }),
        Ok(None) => {}
        Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
            symbol,
            mut candidates,
        }) if candidates.len() > 1 => {
            candidates.sort_unstable();
            candidates.dedup();
            ambiguities_by_symbol.insert(symbol, candidates);
        }
        Err(error) => return Err(error),
    }

    // 2b. Optional `osStopTimer`, only beside a host `osSetTimer` (already
    //     bound or found in this generation): the host timer never links the
    //     guest `OSTimer` (#372), and a host stop beside a guest setter would
    //     answer for timers the host does not own. The setters are its
    //     dependencies: evicting any of them evicts the stop.
    let mut host_set_timers: Vec<u32> = existing_by_symbol
        .get(&HostBindingSymbol::OsSetTimer)
        .cloned()
        .unwrap_or_default();
    host_set_timers.extend(
        raw_matches
            .iter()
            .filter(|matched| matched.symbol == HostBindingSymbol::OsSetTimer)
            .map(|matched| matched.vram),
    );
    host_set_timers.sort_unstable();
    host_set_timers.dedup();
    match (!host_set_timers.is_empty())
        .then(|| discover_stop_timer_host_binding(words, va_start))
        .unwrap_or(Ok(None))
    {
        Ok(Some(binding)) => raw_matches.push(RawDynamicMatch {
            symbol: binding.symbol,
            vram: binding.vram,
            auxiliary_backing: Vec::new(),
            depends_on_bindings: host_set_timers,
        }),
        Ok(None) => {}
        Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
            symbol,
            mut candidates,
        }) if candidates.len() > 1 => {
            candidates.sort_unstable();
            candidates.dedup();
            ambiguities_by_symbol.insert(symbol, candidates);
        }
        Err(error) => return Err(error),
    }

    // 3. Optional legacy `osPiStartDma`.
    match discover_pi_start_dma_host_binding(words, va_start) {
        Ok(Some(binding)) => raw_matches.push(RawDynamicMatch {
            symbol: binding.symbol,
            vram: binding.vram,
            auxiliary_backing: Vec::new(),
            depends_on_bindings: Vec::new(),
        }),
        Ok(None) => {}
        Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
            symbol,
            mut candidates,
        }) if candidates.len() > 1 => {
            candidates.sort_unstable();
            candidates.dedup();
            ambiguities_by_symbol.insert(symbol, candidates);
        }
        Err(error) => return Err(error),
    }

    // 4. Optional programmed IO (`osEPiReadIo` / `osEPiWriteIo`).
    let (pio_matches, pio_ambiguities) =
        probe_programmed_io_host_bindings(words, va_start);
    let mut pio_anchors = Vec::with_capacity(pio_matches.len());
    for matched in pio_matches {
        pio_anchors.push(matched.binding);
        raw_matches.push(RawDynamicMatch {
            symbol: matched.binding.symbol,
            vram: matched.binding.vram,
            auxiliary_backing: vec![DynamicBackingSpan {
                vram: matched.callee_vram,
                words: matched.callee_words,
            }],
            depends_on_bindings: Vec::new(),
        });
    }
    for (symbol, mut candidates) in pio_ambiguities {
        candidates.sort_unstable();
        candidates.dedup();
        ambiguities_by_symbol.insert(symbol, candidates);
    }

    // 5. Optional FlashRAM roles, using programmed-IO anchors from either this
    //    generation or uniquely bound earlier generations.
    for anchor_sym in [
        HostBindingSymbol::OsEPiReadIo,
        HostBindingSymbol::OsEPiWriteIo,
    ] {
        if !pio_anchors.iter().any(|b| b.symbol == anchor_sym) {
            if let Some(vrams) = existing_by_symbol.get(&anchor_sym) {
                if let [vram] = vrams.as_slice() {
                    pio_anchors.push(HostBinding {
                        symbol: anchor_sym,
                        vram: *vram,
                    });
                }
            }
        }
    }
    let epi_write_anchor = pio_anchors
        .iter()
        .find(|b| b.symbol == HostBindingSymbol::OsEPiWriteIo)
        .map(|b| b.vram);
    let epi_read_anchor = pio_anchors
        .iter()
        .find(|b| b.symbol == HostBindingSymbol::OsEPiReadIo)
        .map(|b| b.vram);
    let (flash_bindings, flash_ambiguities) =
        probe_flash_host_bindings(words, va_start, &pio_anchors);
    for binding in flash_bindings {
        let mut deps = Vec::new();
        match binding.symbol {
            HostBindingSymbol::OsFlashInit => {}
            HostBindingSymbol::OsFlashReadId => {
                if let Some(write_vram) = epi_write_anchor {
                    deps.push(write_vram);
                }
            }
            _ => {
                if let Some(write_vram) = epi_write_anchor {
                    deps.push(write_vram);
                }
                if let Some(read_vram) = epi_read_anchor {
                    deps.push(read_vram);
                }
            }
        }
        deps.sort_unstable();
        deps.dedup();
        raw_matches.push(RawDynamicMatch {
            symbol: binding.symbol,
            vram: binding.vram,
            auxiliary_backing: Vec::new(),
            depends_on_bindings: deps,
        });
    }
    for (symbol, mut candidates) in flash_ambiguities {
        candidates.sort_unstable();
        candidates.dedup();
        ambiguities_by_symbol.insert(symbol, candidates);
    }

    Ok((raw_matches, ambiguities_by_symbol))
}

/// Run the structural libultra host-binding recognizers over one newly
/// installed RDRAM code generation.
///
/// Reuses the exact same clean-room structural predicates as boot-bank
/// discovery (`probe_wm_block_runtime_host_bindings`, optional
/// `osStopThread`/`osPiStartDma`, programmed IO, and FlashRAM) with zero
/// per-game address tables and zero fallback heuristics.
pub fn recognize_dynamic_code_generation_host_bindings(
    image: &DynamicCodeGenerationImage<'_>,
) -> Result<DynamicHostBindingRecognition, HostBindingDiscoveryError> {
    if !image.va_start.is_multiple_of(4) {
        return Err(HostBindingDiscoveryError::UnalignedImage);
    }
    let byte_len = u32::try_from(image.words.len())
        .map_err(|_| HostBindingDiscoveryError::AddressOverflow)?
        .checked_mul(4)
        .ok_or(HostBindingDiscoveryError::AddressOverflow)?;
    let va_end = image
        .va_start
        .checked_add(byte_len)
        .ok_or(HostBindingDiscoveryError::AddressOverflow)?;

    let mut existing_by_vram: BTreeMap<u32, HostBindingSymbol> = BTreeMap::new();
    let mut existing_by_symbol: BTreeMap<HostBindingSymbol, Vec<u32>> = BTreeMap::new();
    for &binding in image.already_bound {
        if let Some(&first) = existing_by_vram.get(&binding.vram) {
            if first != binding.symbol {
                return Err(HostBindingDiscoveryError::ConflictingBindingAddress {
                    vram: binding.vram,
                    first,
                    second: binding.symbol,
                });
            }
            continue;
        }
        existing_by_vram.insert(binding.vram, binding.symbol);
        existing_by_symbol
            .entry(binding.symbol)
            .or_default()
            .push(binding.vram);
    }
    for vrams in existing_by_symbol.values_mut() {
        vrams.sort_unstable();
        vrams.dedup();
    }

    if image.words.is_empty() {
        return Ok(DynamicHostBindingRecognition::default());
    }
    let first = probe_generation(image.words, image.va_start, va_end, &existing_by_symbol, true)?;
    // An ambiguity can come from an earlier generation's routine left inside
    // the span. Only the ambiguous roles, and the roles anchored on them, are
    // recognized again with already-bound entries masked out. Every other
    // first-pass result stands, and first-pass matches at bound entries still
    // report address conflicts.
    let retried: BTreeSet<HostBindingSymbol> = first.1.keys().copied().collect();
    let masked = if retried.is_empty() {
        None
    } else {
        mask_bound_entries(image, va_end, &existing_by_vram)
    };
    let (raw_matches, ambiguities_by_symbol) = match &masked {
        None => first,
        Some(masked) => {
            let is_retried = |symbol: HostBindingSymbol| {
                retried.contains(&symbol)
                    || anchor_symbols(symbol)
                        .iter()
                        .any(|anchor| retried.contains(anchor))
            };
            // Call-chain `osRecvMesg` evidence names a target without
            // recognizing its body, so it cannot settle an ambiguity.
            let (second_raw, mut second_ambiguities) =
                probe_generation(masked, image.va_start, va_end, &existing_by_symbol, false)?;
            let (first_raw, first_ambiguities) = first;
            let mut raw_matches: Vec<RawDynamicMatch> = first_raw
                .into_iter()
                .filter(|m| !is_retried(m.symbol) || existing_by_vram.contains_key(&m.vram))
                .collect();
            // A retried `osRecvMesg` must be recognized by its body: the
            // standard probe also accepts a target named only by call chains.
            let structural_recv = discover_recv_mesg_host_binding(masked, image.va_start)
                .ok()
                .flatten()
                .map(|binding| binding.vram);
            raw_matches.extend(second_raw.into_iter().filter(|m| {
                is_retried(m.symbol)
                    && (m.symbol != HostBindingSymbol::OsRecvMesg
                        || Some(m.vram) == structural_recv)
            }));
            let mut ambiguities = BTreeMap::new();
            for (symbol, first_candidates) in first_ambiguities {
                let settled = raw_matches
                    .iter()
                    .any(|m| m.symbol == symbol && !existing_by_vram.contains_key(&m.vram));
                if !settled {
                    let candidates: Vec<u32> = second_ambiguities
                        .remove(&symbol)
                        .unwrap_or(first_candidates)
                        .into_iter()
                        .filter(|vram| !existing_by_vram.contains_key(vram))
                        .collect();
                    if !candidates.is_empty() {
                        ambiguities.insert(symbol, candidates);
                    }
                }
            }
            for (symbol, candidates) in second_ambiguities {
                if is_retried(symbol) {
                    ambiguities.entry(symbol).or_insert(candidates);
                }
            }
            (raw_matches, ambiguities)
        }
    };

    // 6. Canonicalize, deduplicate against `already_bound`, and detect address
    //    conflicts without silently picking a winner.
    let mut grouped_by_vram: BTreeMap<u32, BTreeMap<HostBindingSymbol, RawDynamicMatch>> =
        BTreeMap::new();
    for item in raw_matches {
        let entry = grouped_by_vram
            .entry(item.vram)
            .or_default()
            .entry(item.symbol)
            .or_insert_with(|| RawDynamicMatch {
                symbol: item.symbol,
                vram: item.vram,
                auxiliary_backing: Vec::new(),
                depends_on_bindings: Vec::new(),
            });
        entry.auxiliary_backing.extend(item.auxiliary_backing);
        entry.auxiliary_backing.sort_unstable();
        entry.auxiliary_backing.dedup();
        entry.depends_on_bindings.extend(item.depends_on_bindings);
        entry.depends_on_bindings.sort_unstable();
        entry.depends_on_bindings.dedup();
    }

    let mut bindings = Vec::new();
    let mut conflicts = Vec::new();
    for (vram, symbol_map) in grouped_by_vram {
        if let Some(&existing) = existing_by_vram.get(&vram) {
            for symbol in symbol_map.keys().copied() {
                if symbol != existing {
                    conflicts.push(DynamicHostBindingConflict {
                        vram,
                        existing,
                        conflicting: symbol,
                    });
                }
            }
            continue;
        }
        if symbol_map.len() == 1 {
            let (_, matched) = symbol_map.into_iter().next().expect("single symbol entry");
            let backing_words =
                backing_words_for_match(image.words, image.va_start, vram, matched.symbol);
            bindings.push(DynamicRecognizedHostBinding {
                symbol: matched.symbol,
                vram,
                backing_words,
                auxiliary_backing: matched.auxiliary_backing,
                depends_on_bindings: matched.depends_on_bindings,
            });
        } else {
            let mut iter = symbol_map.keys().copied();
            if let Some(first) = iter.next() {
                for other in iter {
                    conflicts.push(DynamicHostBindingConflict {
                        vram,
                        existing: first,
                        conflicting: other,
                    });
                }
            }
        }
    }

    bindings.sort_unstable_by_key(|binding| (binding.vram, binding.symbol));
    conflicts.sort_unstable();
    let ambiguities = ambiguities_by_symbol
        .into_iter()
        .map(|(symbol, candidates)| DynamicHostBindingAmbiguity { symbol, candidates })
        .collect();

    let running_thread_global = running_thread_global_of_new_bindings(image, &bindings)?;
    Ok(DynamicHostBindingRecognition {
        bindings,
        ambiguities,
        conflicts,
        running_thread_global,
    })
}

/// The running-thread global named by this scan's newly bound thread-priority
/// routines. Both routines read the same global in libultra, so two bodies
/// that disagree fail loudly, as boot-bank discovery does.
fn running_thread_global_of_new_bindings(
    image: &DynamicCodeGenerationImage<'_>,
    bindings: &[DynamicRecognizedHostBinding],
) -> Result<Option<u32>, HostBindingDiscoveryError> {
    let body = |symbol: HostBindingSymbol, len: usize| {
        let binding = bindings.iter().find(|b| b.symbol == symbol)?;
        let index = ((binding.vram - image.va_start) / 4) as usize;
        image.words.get(index..(index + len).min(image.words.len()))
    };
    let get = body(HostBindingSymbol::OsGetThreadPri, GET_THREAD_PRI_WORDS)
        .map(get_thread_pri_running_thread_global);
    let set = body(HostBindingSymbol::OsSetThreadPri, SET_THREAD_PRI_WORDS)
        .and_then(set_thread_pri_global);
    match (get, set) {
        (Some(get_thread_pri), Some(set_thread_pri)) if get_thread_pri != set_thread_pri => Err(
            HostBindingDiscoveryError::InconsistentRunningThreadGlobals {
                get_thread_pri,
                set_thread_pri,
            },
        ),
        (get, set) => Ok(get.or(set)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u32 = 0x8002_0000;

    fn jal_word(target_vram: u32) -> u32 {
        (3 << 26) | ((target_vram >> 2) & 0x03ff_ffff)
    }

    /// Minimal synthetic register-resident `osSpTaskYielded` body matching
    /// `sp_task::is_sp_task_yielded_register_resident`.
    fn synthetic_sp_task_yielded(status_helper_vram: u32) -> Vec<u32> {
        vec![
            0x27bd_ffe8,                  // addiu $sp, $sp, -24
            0xafb0_0010,                  // sw $s0, 16($sp)
            0xafbf_0014,                  // sw $ra, 20($sp)
            jal_word(status_helper_vram), // jal __osSpGetStatus
            0x0080_8021,                  // addu $s0, $a0, $zero
            0x0002_2202,                  // srl $a0, $v0, 8
            0x3042_0080,                  // andi $v0, $v0, 0x80
            0x1040_0006,                  // beq $v0, $zero, +6
            0x3084_0001,                  // andi $a0, $a0, 1
            0x8e02_0004,                  // lw $v0, 4($s0)
            0x2403_fffd,                  // addiu $v1, $zero, -3
            0x0044_1025,                  // or $v0, $v0, $a0
            0x0043_1024,                  // and $v0, $v0, $v1
            0xae02_0004,                  // sw $v0, 4($s0)
            0x0080_1021,                  // addu $v0, $a0, $zero
            0x8fbf_0014,                  // lw $ra, 20($sp)
            0x8fb0_0010,                  // lw $s0, 16($sp)
            0x03e0_0008,                  // jr $ra
            0x27bd_0018,                  // addiu $sp, $sp, 24
        ]
    }

    /// Minimal synthetic `osSpTaskLoad` body (spilled form) + `osSpTaskStartGo`
    /// + `osSpTaskYield` sharing `(busy_vram, set_status_vram)`.
    fn synthetic_sp_task_group(
        busy_vram: u32,
        set_status_vram: u32,
        dma_vram: u32,
        setup_vram: u32,
        set_pc_vram: u32,
    ) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
        // Construct an 84-word spilled `osSpTaskLoad` matching `sp_task_load_helpers`.
        let mut load = vec![0u32; 84];
        load[0] = 0x27bd_ffc0; // addiu $sp, $sp, -64
        load[1] = 0xafa4_0040; // sw $a0, 64($sp)
        load[2] = jal_word(setup_vram); // first call -> $v0 = V::Task
        load[3] = 0x0000_0000; // nop
        load[4] = 0xafa2_0020; // sw $v0, 32($sp) (spill Task)
        load[5] = 0x8fa8_0020; // lw $t0, 32($sp) (Task)
        load[6] = 0x8d09_0004; // lw $t1, 4($t0) (Flags)
        load[7] = 0x312a_0001; // andi $t2, $t1, 1 (saw_bit_one)
        load[8] = 0x240b_fffe; // addiu $t3, $zero, -2 (MinusTwo)
        load[9] = 0x012b_4824; // and $t1, $t1, $t3 (Cleared)
        load[10] = 0xad09_0004; // sw $t1, 4($t0) (cleared_bit_zero)
        load[11] = 0x2404_2b00; // addiu $a0, $zero, 0x2b00 (Status)
        load[12] = jal_word(set_status_vram); // set_status
        load[13] = 0x0000_0000;
        load[14] = 0x3c04_0400; // lui $a0, 0x0400
        load[15] = 0x3484_1000; // ori $a0, $a0, 0x1000
        load[16] = jal_word(set_pc_vram); // set_pc
        load[17] = 0x0000_0000;
        load[18] = 0x2404_0001; // addiu $a0, $zero, 1 (One)
        load[19] = 0x3c05_0400; // lui $a1, 0x0400 (SpMemoryBase)
        load[20] = 0x34a5_0fc0; // ori $a1, $a1, 0x0fc0 (AddrFc0)
        load[21] = 0x8fa6_0020; // lw $a2, 32($sp) (Task)
        load[22] = 0x2407_0040; // addiu $a3, $zero, 0x40 (SixtyFour)
        load[23] = jal_word(dma_vram); // task_dma
        load[24] = 0x0000_0000;
        load[25] = jal_word(busy_vram); // busy
        load[26] = 0x0000_0000;
        load[27] = 0x1440_fffd; // bne $v0, $zero, -3 (busy poll -> load[25])
        load[28] = 0x0000_0000;
        load[29] = 0x8fa8_0020; // lw $t0, 32($sp) (Task)
        load[30] = 0x8d06_0008; // lw $a2, 8($t0) (Field8)
        load[31] = 0x8d07_000c; // lw $a3, 12($t0) (Field12)
        load[32] = 0x2404_0001; // addiu $a0, $zero, 1 (One)
        load[33] = 0x3c05_0400; // lui $a1, 0x0400 (SpMemoryBase)
        load[34] = 0x34a5_1000; // ori $a1, $a1, 0x1000 (Addr1000)
        load[35] = jal_word(dma_vram); // boot_dma
        load[36] = 0x0000_0000;
        load[82] = 0x03e0_0008; // jr $ra
        load[83] = 0x27bd_0040; // addiu $sp, $sp, 64

        let start_go = vec![
            0x27bd_ffe8,               // addiu $sp, $sp, -24
            0xafbf_0014,               // sw $ra, 20($sp)
            jal_word(busy_vram),       // jal __osSpDeviceBusy
            0x0000_0000,               // nop
            0x1440_fffd,               // bne $v0, $zero, -3 (-> jal busy_vram)
            0x0000_0000,               // nop
            jal_word(set_status_vram), // jal __osSpSetStatus
            0x2404_0125,               // addiu $a0, $zero, 0x125
            0x8fbf_0014,               // lw $ra, 20($sp)
            0x03e0_0008,               // jr $ra
            0x27bd_0018,               // addiu $sp, $sp, 24
        ];

        let task_yield = vec![
            0x27bd_ffe8,               // addiu $sp, $sp, -24
            0xafbf_0014,               // sw $ra, 20($sp)
            jal_word(set_status_vram), // jal __osSpSetStatus
            0x2404_0400,               // addiu $a0, $zero, 0x400
            0x8fbf_0014,               // lw $ra, 20($sp)
            0x03e0_0008,               // jr $ra
            0x27bd_0018,               // addiu $sp, $sp, 24
        ];

        (load, start_go, task_yield)
    }

    fn synthetic_get_thread_pri(running_thread_global: u32) -> Vec<u32> {
        let hi = ((running_thread_global.wrapping_add(0x8000)) >> 16) as u16;
        let lo = running_thread_global as u16;
        vec![
            0x1480_0003,                 // bne $a0, $zero, +3
            0x0000_0000,                 // nop
            0x3c04_0000 | u32::from(hi), // lui $a0, hi
            0x8c84_0000 | u32::from(lo), // lw $a0, lo($a0)
            0x03e0_0008,                 // jr $ra
            0x8c82_0004,                 // lw $v0, 4($a0)
        ]
    }

    #[test]
    fn recognizes_post_decompression_sp_task_group_with_trimmed_bodies_and_dependencies() {
        let (load, start_go, task_yield) = synthetic_sp_task_group(
            0x8000_3100,
            0x8000_3200,
            0x8000_3300,
            0x8000_3400,
            0x8000_3500,
        );
        let yielded = synthetic_sp_task_yielded(0x8000_3600);

        let mut words = vec![0u32; 256];
        // Place `start_go` immediately after `load` (at +88 words, well inside
        // `SP_TASK_LOAD_MAX_WORDS = 131`) to prove trimmed `backing_words`
        // prevents `OsSpTaskLoad` from overlapping `OsSpTaskStartGo`.
        let load_off = 8usize;
        let start_go_off = load_off + load.len() + 4;
        let yield_off = 160usize;
        let yielded_off = 200usize;
        words[load_off..load_off + load.len()].copy_from_slice(&load);
        words[start_go_off..start_go_off + start_go.len()].copy_from_slice(&start_go);
        words[yield_off..yield_off + task_yield.len()].copy_from_slice(&task_yield);
        words[yielded_off..yielded_off + yielded.len()].copy_from_slice(&yielded);

        let already_bound = vec![HostBinding {
            symbol: HostBindingSymbol::OsCreateThread,
            vram: 0x8000_2f20,
        }];
        let image = DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &already_bound,
        };
        let result = recognize_dynamic_code_generation_host_bindings(&image).unwrap();
        assert!(
            result.ambiguities.is_empty(),
            "ambiguities={:?}",
            result.ambiguities
        );
        assert!(
            result.conflicts.is_empty(),
            "conflicts={:?}",
            result.conflicts
        );
        let load_vram = BASE + (load_off as u32) * 4;
        let start_go_vram = BASE + (start_go_off as u32) * 4;
        assert_eq!(
            result.bindings,
            vec![
                DynamicRecognizedHostBinding {
                    symbol: HostBindingSymbol::OsSpTaskLoad,
                    vram: load_vram,
                    backing_words: load.len() as u32,
                    auxiliary_backing: Vec::new(),
                    depends_on_bindings: Vec::new(),
                },
                DynamicRecognizedHostBinding {
                    symbol: HostBindingSymbol::OsSpTaskStartGo,
                    vram: start_go_vram,
                    backing_words: start_go.len() as u32,
                    auxiliary_backing: Vec::new(),
                    depends_on_bindings: vec![load_vram],
                },
                DynamicRecognizedHostBinding {
                    symbol: HostBindingSymbol::OsSpTaskYield,
                    vram: BASE + (yield_off as u32) * 4,
                    backing_words: task_yield.len() as u32,
                    auxiliary_backing: Vec::new(),
                    depends_on_bindings: vec![load_vram],
                },
                DynamicRecognizedHostBinding {
                    symbol: HostBindingSymbol::OsSpTaskYielded,
                    vram: BASE + (yielded_off as u32) * 4,
                    backing_words: yielded.len() as u32,
                    auxiliary_backing: Vec::new(),
                    depends_on_bindings: Vec::new(),
                },
            ]
        );
        assert!(
            load_vram + result.bindings[0].backing_words * 4 <= start_go_vram,
            "trimmed OsSpTaskLoad backing span must not overlap adjacent OsSpTaskStartGo"
        );

        // Rescanning with the discovered bindings installed is idempotent.
        let mut combined = already_bound;
        combined.extend(result.bindings.iter().map(|b| HostBinding {
            symbol: b.symbol,
            vram: b.vram,
        }));
        let second = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &combined,
        })
        .unwrap();
        assert!(second.bindings.is_empty());
        assert!(second.ambiguities.is_empty());
        assert!(second.conflicts.is_empty());
    }

    #[test]
    fn ambiguous_dynamic_role_is_reported_and_never_guessed() {
        let yielded = synthetic_sp_task_yielded(0x8000_3600);
        let mut words = vec![0u32; 96];
        words[4..4 + yielded.len()].copy_from_slice(&yielded);
        words[48..48 + yielded.len()].copy_from_slice(&yielded);

        let result = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &[],
        })
        .unwrap();
        assert!(result.bindings.is_empty());
        assert!(result.conflicts.is_empty());
        assert_eq!(
            result.ambiguities,
            vec![DynamicHostBindingAmbiguity {
                symbol: HostBindingSymbol::OsSpTaskYielded,
                candidates: vec![BASE + 16, BASE + 192],
            }]
        );
    }

    #[test]
    fn already_bound_copy_does_not_make_the_new_copy_ambiguous() {
        let yielded = synthetic_sp_task_yielded(0x8000_3600);
        let mut words = vec![0u32; 96];
        words[4..4 + yielded.len()].copy_from_slice(&yielded);
        words[48..48 + yielded.len()].copy_from_slice(&yielded);

        let result = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &[HostBinding {
                symbol: HostBindingSymbol::OsSpTaskYielded,
                vram: BASE + 16,
            }],
        })
        .unwrap();
        assert!(result.ambiguities.is_empty());
        assert!(result.conflicts.is_empty());
        assert_eq!(
            result
                .bindings
                .iter()
                .map(|b| (b.symbol, b.vram))
                .collect::<Vec<_>>(),
            vec![(HostBindingSymbol::OsSpTaskYielded, BASE + 192)]
        );
    }

    #[test]
    fn an_already_bound_sp_task_family_leaves_the_new_copy_unambiguous() {
        let (load, start_go, task_yield) = synthetic_sp_task_group(
            0x8000_3100,
            0x8000_3200,
            0x8000_3300,
            0x8000_3400,
            0x8000_3500,
        );
        let copy = |words: &mut [u32], at: usize| -> [usize; 3] {
            let start_go_at = at + load.len() + 4;
            let yield_at = start_go_at + start_go.len() + 4;
            words[at..at + load.len()].copy_from_slice(&load);
            words[start_go_at..start_go_at + start_go.len()].copy_from_slice(&start_go);
            words[yield_at..yield_at + task_yield.len()].copy_from_slice(&task_yield);
            [at, start_go_at, yield_at]
        };
        let mut words = vec![0u32; 512];
        let first = copy(&mut words, 8);
        let second = copy(&mut words, 256);
        let vram = |off: usize| BASE + (off as u32) * 4;
        let symbols = [
            HostBindingSymbol::OsSpTaskLoad,
            HostBindingSymbol::OsSpTaskStartGo,
            HostBindingSymbol::OsSpTaskYield,
        ];
        let already_bound: Vec<HostBinding> = symbols
            .iter()
            .zip(first)
            .map(|(&symbol, off)| HostBinding {
                symbol,
                vram: vram(off),
            })
            .collect();

        let result = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &already_bound,
        })
        .unwrap();
        assert!(result.ambiguities.is_empty(), "{:?}", result.ambiguities);
        assert!(result.conflicts.is_empty(), "{:?}", result.conflicts);
        assert_eq!(
            result
                .bindings
                .iter()
                .map(|b| (b.symbol, b.vram, b.depends_on_bindings.clone()))
                .collect::<Vec<_>>(),
            vec![
                (symbols[0], vram(second[0]), Vec::new()),
                (symbols[1], vram(second[1]), vec![vram(second[0])]),
                (symbols[2], vram(second[2]), vec![vram(second[0])]),
            ]
        );
    }

    #[test]
    fn a_bound_sp_task_load_still_anchors_its_unbound_dependents() {
        let (load, start_go, task_yield) = synthetic_sp_task_group(
            0x8000_3100,
            0x8000_3200,
            0x8000_3300,
            0x8000_3400,
            0x8000_3500,
        );
        let mut words = vec![0u32; 256];
        let load_off = 8usize;
        let start_go_off = load_off + load.len() + 4;
        let yield_off = start_go_off + start_go.len() + 4;
        words[load_off..load_off + load.len()].copy_from_slice(&load);
        words[start_go_off..start_go_off + start_go.len()].copy_from_slice(&start_go);
        words[yield_off..yield_off + task_yield.len()].copy_from_slice(&task_yield);
        let load_vram = BASE + (load_off as u32) * 4;

        let result = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &[HostBinding {
                symbol: HostBindingSymbol::OsSpTaskLoad,
                vram: load_vram,
            }],
        })
        .unwrap();
        assert!(result.ambiguities.is_empty(), "{:?}", result.ambiguities);
        assert!(result.conflicts.is_empty(), "{:?}", result.conflicts);
        assert_eq!(
            result
                .bindings
                .iter()
                .map(|b| (b.symbol, b.vram, b.depends_on_bindings.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    HostBindingSymbol::OsSpTaskStartGo,
                    BASE + (start_go_off as u32) * 4,
                    vec![load_vram]
                ),
                (
                    HostBindingSymbol::OsSpTaskYield,
                    BASE + (yield_off as u32) * 4,
                    vec![load_vram]
                ),
            ]
        );
    }

    #[test]
    fn an_unrelated_ambiguity_keeps_dependents_of_a_bound_sp_task_load() {
        let (load, start_go, task_yield) = synthetic_sp_task_group(
            0x8000_3100,
            0x8000_3200,
            0x8000_3300,
            0x8000_3400,
            0x8000_3500,
        );
        let yielded = synthetic_sp_task_yielded(0x8000_3600);
        let mut words = vec![0u32; 320];
        let load_off = 8usize;
        let start_go_off = load_off + load.len() + 4;
        let yield_off = start_go_off + start_go.len() + 4;
        words[load_off..load_off + load.len()].copy_from_slice(&load);
        words[start_go_off..start_go_off + start_go.len()].copy_from_slice(&start_go);
        words[yield_off..yield_off + task_yield.len()].copy_from_slice(&task_yield);
        // Two unbound copies of an unrelated role.
        words[240..240 + yielded.len()].copy_from_slice(&yielded);
        words[280..280 + yielded.len()].copy_from_slice(&yielded);
        let load_vram = BASE + (load_off as u32) * 4;

        let result = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &[HostBinding {
                symbol: HostBindingSymbol::OsSpTaskLoad,
                vram: load_vram,
            }],
        })
        .unwrap();
        assert_eq!(
            result
                .ambiguities
                .iter()
                .map(|a| (a.symbol, a.candidates.clone()))
                .collect::<Vec<_>>(),
            vec![(
                HostBindingSymbol::OsSpTaskYielded,
                vec![BASE + 240 * 4, BASE + 280 * 4]
            )]
        );
        assert_eq!(
            result
                .bindings
                .iter()
                .map(|b| (b.symbol, b.depends_on_bindings.clone()))
                .collect::<Vec<_>>(),
            vec![
                (HostBindingSymbol::OsSpTaskStartGo, vec![load_vram]),
                (HostBindingSymbol::OsSpTaskYield, vec![load_vram]),
            ]
        );
    }

    #[test]
    fn every_candidate_already_bound_leaves_nothing_new() {
        let yielded = synthetic_sp_task_yielded(0x8000_3600);
        let mut words = vec![0u32; 96];
        words[4..4 + yielded.len()].copy_from_slice(&yielded);
        words[48..48 + yielded.len()].copy_from_slice(&yielded);
        let bound = [BASE + 16, BASE + 192].map(|vram| HostBinding {
            symbol: HostBindingSymbol::OsSpTaskYielded,
            vram,
        });

        let result = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &bound,
        })
        .unwrap();
        assert!(result.bindings.is_empty());
        assert!(result.ambiguities.is_empty());
        assert!(result.conflicts.is_empty());
    }

    #[test]
    fn conflicting_existing_binding_is_reported_and_excluded() {
        let yielded = synthetic_sp_task_yielded(0x8000_3600);
        let mut words = vec![0u32; 48];
        words[4..4 + yielded.len()].copy_from_slice(&yielded);
        let target = BASE + 16;

        let result = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &[HostBinding {
                symbol: HostBindingSymbol::OsGetThreadPri,
                vram: target,
            }],
        })
        .unwrap();
        assert!(result.bindings.is_empty());
        assert!(result.ambiguities.is_empty());
        assert_eq!(
            result.conflicts,
            vec![DynamicHostBindingConflict {
                vram: target,
                existing: HostBindingSymbol::OsGetThreadPri,
                conflicting: HostBindingSymbol::OsSpTaskYielded,
            }]
        );
    }

    #[test]
    fn allows_second_copy_of_symbol_at_distinct_vram_in_later_generation() {
        let pri = synthetic_get_thread_pri(0x8000_6340);
        let mut words = vec![0u32; 32];
        words[4..4 + pri.len()].copy_from_slice(&pri);

        let result = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: BASE,
            words: &words,
            already_bound: &[HostBinding {
                symbol: HostBindingSymbol::OsGetThreadPri,
                vram: 0x8000_4560,
            }],
        })
        .unwrap();
        assert!(result.ambiguities.is_empty());
        assert!(result.conflicts.is_empty());
        assert_eq!(
            result.bindings,
            vec![DynamicRecognizedHostBinding {
                symbol: HostBindingSymbol::OsGetThreadPri,
                vram: BASE + 16,
                backing_words: 6,
                auxiliary_backing: Vec::new(),
                depends_on_bindings: Vec::new(),
            }]
        );
    }

    #[test]
    fn rejects_unaligned_or_overflowing_images_and_conflicting_already_bound() {
        let unaligned =
            recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
                va_start: BASE + 2,
                words: &[0; 4],
                already_bound: &[],
            });
        assert_eq!(unaligned, Err(HostBindingDiscoveryError::UnalignedImage));

        let overflow =
            recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
                va_start: 0xffff_fffc,
                words: &[0; 2],
                already_bound: &[],
            });
        assert_eq!(overflow, Err(HostBindingDiscoveryError::AddressOverflow));

        let conflict =
            recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
                va_start: BASE,
                words: &[0; 4],
                already_bound: &[
                    HostBinding {
                        symbol: HostBindingSymbol::OsGetThreadPri,
                        vram: 0x8000_1000,
                    },
                    HostBinding {
                        symbol: HostBindingSymbol::OsSetThreadPri,
                        vram: 0x8000_1000,
                    },
                ],
            });
        assert_eq!(
            conflict,
            Err(HostBindingDiscoveryError::ConflictingBindingAddress {
                vram: 0x8000_1000,
                first: HostBindingSymbol::OsGetThreadPri,
                second: HostBindingSymbol::OsSetThreadPri,
            })
        );
    }

    #[test]
    fn cross_generation_flash_recognition_records_programmed_io_dependencies() {
        let epi_write = 0x8000_4000u32;
        let epi_read = 0x8000_4100u32;
        // Synthetic `osFlashClearStatus`: prologue, lui 0xd200, two calls to
        // `osEPiWriteIo`, no `osEPiReadIo`, no `sb`, epilogue.
        let clear_status = vec![
            0x27bd_ffe8,         // addiu $sp, $sp, -24
            0xafbf_0014,         // sw $ra, 20($sp)
            0x3c06_d200,         // lui $a2, 0xd200
            jal_word(epi_write), // jal osEPiWriteIo
            0x0000_0000,         // nop
            jal_word(epi_write), // jal osEPiWriteIo
            0x0000_0000,         // nop
            0x8fbf_0014,         // lw $ra, 20($sp)
            0x03e0_0008,         // jr $ra
            0x27bd_0018,         // addiu $sp, $sp, 24
        ];
        let mut words = vec![0u32; 64];
        words[8..8 + clear_status.len()].copy_from_slice(&clear_status);

        // Without anchors in `already_bound`, Flash command routines cannot be anchored.
        let unanchored =
            recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
                va_start: BASE,
                words: &words,
                already_bound: &[],
            })
            .unwrap();
        assert!(unanchored.bindings.is_empty());

        // With `osEPiWriteIo` + `osEPiReadIo` in `already_bound`, `osFlashClearStatus`
        // resolves with trimmed body length and explicit anchor dependencies.
        let anchored =
            recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
                va_start: BASE,
                words: &words,
                already_bound: &[
                    HostBinding {
                        symbol: HostBindingSymbol::OsEPiWriteIo,
                        vram: epi_write,
                    },
                    HostBinding {
                        symbol: HostBindingSymbol::OsEPiReadIo,
                        vram: epi_read,
                    },
                ],
            })
            .unwrap();
        assert!(anchored.ambiguities.is_empty());
        assert!(anchored.conflicts.is_empty());
        assert_eq!(
            anchored.bindings,
            vec![DynamicRecognizedHostBinding {
                symbol: HostBindingSymbol::OsFlashClearStatus,
                vram: BASE + 32,
                backing_words: clear_status.len() as u32,
                auxiliary_backing: Vec::new(),
                depends_on_bindings: vec![epi_write, epi_read],
            }]
        );
    }

    #[test]
    fn programmed_io_records_raw_callee_auxiliary_backing_and_supports_non_kseg0_segment() {
        // Test with a non-KSEG0 (KSEG1) base `0xa002_0000` to explicitly cover
        // MIPS J-type segment-relative target reconstruction `(va_start & 0xf000_0000) | (target << 2)`.
        let base = 0xa002_0000u32;
        let acquire_vram = base + 0x10;
        let release_vram = base + 0x20;
        let raw_write_off = 48usize;
        let raw_write_vram = base + (raw_write_off as u32) * 4;
        let wrapper_off = 12usize;

        let wrapper = vec![
            0x27bd_ffe0,            // addiu $sp, $sp, -32
            0xafbf_001c,            // sw $ra, 28($sp)
            0x0080_8021,            // addu $s0, $a0, $zero
            0x00a0_8821,            // addu $s1, $a1, $zero
            0x00c0_9021,            // addu $s2, $a2, $zero
            jal_word(acquire_vram), // jal __osPiGetAccess
            0x0000_0000,            // nop
            0x0200_2021,            // addu $a0, $s0, $zero
            0x0220_2821,            // addu $a1, $s1, $zero
            0x0240_3021,            // addu $a2, $s2, $zero
            jal_word(raw_write_vram),
            0x0000_0000, // nop
            jal_word(release_vram),
            0x0000_0000, // nop
            0x8fbf_001c, // lw $ra, 28($sp)
            0x03e0_0008, // jr $ra
            0x27bd_0020, // addiu $sp, $sp, 32
        ];
        // Minimal raw EPI write callee: `lw $t0, 12($a0); lui $t1, 0xa000; or $t0, $t0, $t1; sw $a2, 0($t0); jr $ra; nop`.
        let raw_write = vec![
            0x8c88_000c, // lw $t0, 12($a0)
            0x3c09_a000, // lui $t1, 0xa000
            0x0109_4025, // or $t0, $t0, $t1
            0xad06_0000, // sw $a2, 0($t0)
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ];

        let mut words = vec![0u32; 96];
        words[wrapper_off..wrapper_off + wrapper.len()].copy_from_slice(&wrapper);
        words[raw_write_off..raw_write_off + raw_write.len()].copy_from_slice(&raw_write);

        let result = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
            va_start: base,
            words: &words,
            already_bound: &[],
        })
        .unwrap();
        assert!(result.ambiguities.is_empty());
        assert!(result.conflicts.is_empty());
        assert_eq!(
            result.bindings,
            vec![DynamicRecognizedHostBinding {
                symbol: HostBindingSymbol::OsEPiWriteIo,
                vram: base + (wrapper_off as u32) * 4,
                backing_words: wrapper.len() as u32,
                auxiliary_backing: vec![DynamicBackingSpan {
                    vram: raw_write_vram,
                    words: (words.len() - raw_write_off) as u32,
                }],
                depends_on_bindings: Vec::new(),
            }]
        );
    }
}
