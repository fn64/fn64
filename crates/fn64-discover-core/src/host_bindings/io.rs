//! `osViSiHandler`/PI-device-busy, raw EPI device I/O, and the boot-side
//! `discover_*` entry points: drive-ROM init, SI device busy, create-thread,
//! overlay loader, RSP task, timer, and the top-level WM-block catalog.

use super::core::{
    absolute_from_lui_offset, collapse_overlapping_runs, imm, is_addiu, is_jr_ra, is_lui, is_lw,
    jal_field, jal_target, op, rd, resolve_call_value, rs, rt, unique_entry_match, unique_match,
    CallValue, HostBinding, HostBindingDiscoveryError, HostBindingSymbol,
};
use super::mesg::{
    cart_rom_init_handle_va, is_create_mesg_queue, is_epi_start_dma, is_jam_mesg, is_pi_start_dma,
    is_recv_mesg, is_send_mesg, is_set_event_mesg, CART_ROM_INIT_WORDS, CREATE_MESG_QUEUE_WORDS,
    EPI_START_DMA_WORDS, JAM_MESG_WORDS, PI_START_DMA_WORDS, RECV_MESG_WORDS, SEND_MESG_WORDS,
    SET_EVENT_MESG_WORDS,
};
use super::sp_task::{
    is_sp_task_start_go, is_sp_task_yield, is_sp_task_yielded, unique_sp_task_load_match,
    SP_TASK_START_GO_MAX_WORDS, SP_TASK_YIELDED_MAX_WORDS, SP_TASK_YIELD_MAX_WORDS,
};
use super::thread::{
    is_get_thread_pri, is_set_thread_pri, is_start_thread, is_stop_thread,
    unique_create_thread_match, GET_THREAD_PRI_WORDS, SET_THREAD_PRI_WORDS, START_THREAD_WORDS,
    STOP_THREAD_WORDS,
};
use super::timer::{is_set_timer, is_stop_timer, SET_TIMER_WORDS, STOP_TIMER_WORDS};

pub(super) const DRIVE_ROM_INIT_WORDS: usize = 20;
pub(super) const SI_DEVICE_BUSY_WORDS: usize = 11;

pub(super) fn is_si_device_busy(words: &[u32]) -> bool {
    if words.len() < 6 || op(words[0]) != 0x0f || words[0] as u16 != 0xa480 {
        return false;
    }
    let mut hi = [None; 32];
    let mut status = [false; 32];
    let mut masked = [false; 32];
    let mut loaded_status = false;
    let mut normalized = false;
    let mut returned = false;
    for (index, &word) in words.iter().enumerate() {
        match op(word) {
            0x0f => hi[rt(word) as usize] = Some((word & 0xffff) << 16),
            0x0d => {
                let base = rs(word) as usize;
                let dst = rt(word) as usize;
                hi[dst] = hi[base].map(|value| value | u32::from(word as u16));
            }
            0x23 => {
                let base = rs(word) as usize;
                let dst = rt(word) as usize;
                let absolute =
                    hi[base].map(|value| value.wrapping_add(i32::from(imm(word)) as u32));
                status[dst] = absolute == Some(0xa480_0018);
                loaded_status |= status[dst];
                hi[dst] = None;
            }
            0x0c => {
                let dst = rt(word) as usize;
                masked[dst] = status[rs(word) as usize] && imm(word) == 3;
                hi[dst] = None;
            }
            0x04 | 0x05 => {
                normalized |= (masked[rs(word) as usize] && rt(word) == 0)
                    || (masked[rt(word) as usize] && rs(word) == 0);
            }
            0 => match word & 0x3f {
                0x2a | 0x2b => {
                    normalized |= (masked[rs(word) as usize] && rt(word) == 0)
                        || (masked[rt(word) as usize] && rs(word) == 0);
                }
                0x08 => {
                    if rs(word) == 31 {
                        if let Some(&slot) = words.get(index + 1) {
                            if op(slot) == 0 && matches!(slot & 0x3f, 0x2a | 0x2b) {
                                normalized |= (masked[rs(slot) as usize] && rt(slot) == 0)
                                    || (masked[rt(slot) as usize] && rs(slot) == 0);
                            }
                        }
                        returned = true;
                        break;
                    }
                }
                0x20 | 0x21 | 0x25 => {
                    let src = if rt(word) == 0 {
                        rs(word)
                    } else if rs(word) == 0 {
                        rt(word)
                    } else {
                        0
                    };
                    if rd(word) != 0 {
                        masked[rd(word) as usize] = masked[src as usize];
                        status[rd(word) as usize] = status[src as usize];
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    loaded_status && normalized && returned
}

/// The body of a public `__osEPiRaw{Read,Write}Io`, validated through the
/// wrapper that calls it.
///
/// Every clause is a published property of the routine rather than of one
/// compilation: `OSPiHandle.baseAddress` lives at the documented offset 12, the
/// caller's `devAddr` is ORed into it, the result is forced to the uncached
/// KSEG1 view, and exactly one device access is performed through the pointer
/// so formed. A routine that never builds an uncached PI device pointer out of
/// `handle + 12` is not this routine, whatever else it resembles.
///
/// This exists because the wrapper shape alone is not decisive. A routine that
/// preserves three arguments across a bracketed call is a common compiler
/// idiom; measured over a 287-ROM corpus it is what Rogue Squadron's
/// table-search helper and Turok 3's forwarding wrappers look like too.
/// Checking the callee is what separates PI device IO from those.
pub(super) fn is_raw_epi_device_io(words: &[u32]) -> bool {
    words.iter().enumerate().any(|(index, word)| {
        // The handle's public `baseAddress` field, loaded from `$a0`.
        if !(op(*word) == 0x23 && imm(*word) == 12 && rs(*word) == 4) {
            return false;
        }
        let tail = &words[index + 1..words.len().min(index + 6)];
        // The uncached KSEG1 device view, the devAddr merge, and the single
        // access through the resulting pointer.
        tail.iter()
            .any(|word| op(*word) == 0x0f && rs(*word) == 0 && (*word & 0xffff) == 0xa000)
            && tail
                .iter()
                .any(|word| op(*word) == 0 && word & 0x3f == 0x25)
            && tail
                .iter()
                .any(|word| op(*word) == 0x23 || op(*word) == 0x2b)
    })
}

/// Recognize the public `osEPiWriteIo(OSPiHandle *, u32 devAddr, u32 data)` and
/// `osEPiReadIo(OSPiHandle *, u32 devAddr, u32 *data)`.
///
/// Both are the same published shape -- acquire the PI bus, perform one raw
/// device access, release it -- and differ only in which raw routine sits in
/// the middle. The caller resolves that distinction; this predicate identifies
/// the bracketed-IO shape and returns the three call targets in program order.
///
/// The clauses, each a property of the public routine:
///
/// * it builds a stack frame with a negative immediate and restores exactly
///   that frame in the `jr $ra` delay slot;
/// * it saves `$ra`, because it makes calls;
/// * each of the three o32 arguments is moved to a callee-saved register
///   before the first call, since each must survive it;
/// * it makes exactly three calls, in the order acquire, raw op, release;
/// * acquire and release are distinct entry points (`__osPiGetAccess` and
///   `__osPiRelAccess` are different routines);
/// * the acquire call is argument-free -- `__osPiGetAccess(void)` takes no
///   arguments, so nothing may write `$a0`/`$a1`/`$a2` before it; and
/// * the three preserved arguments are routed back into `$a0`/`$a1`/`$a2` for
///   the raw op.
///
/// No register number, instruction schedule, frame size, or address is pinned.
/// The argument-free-acquire clause is the one that rejects the generic
/// three-argument forwarding wrapper this otherwise resembles.
pub(super) fn epi_io_wrapper_targets(words: &[u32]) -> Option<(u32, u32, u32)> {
    if !(is_addiu(words[0], 29, 29, imm(words[0])) && imm(words[0]) < 0) {
        return None;
    }
    let frame = imm(words[0]);
    // The frame this routine created must be the frame it tears down.
    let end = (4..words.len().saturating_sub(1))
        .find(|index| is_jr_ra(words[*index]) && is_addiu(words[index + 1], 29, 29, -frame))?;
    let body = &words[..end];
    if !body
        .iter()
        .any(|word| op(*word) == 0x2b && rt(*word) == 31 && rs(*word) == 29)
    {
        return None;
    }

    let calls = body
        .iter()
        .enumerate()
        .filter_map(|(index, word)| jal_field(*word).map(|target| (index, target)))
        .collect::<Vec<_>>();
    let [(acquire_at, acquire), (raw_at, raw), (_, release)] = calls[..] else {
        return None;
    };
    if acquire == release || !(acquire_at < raw_at) {
        return None;
    }

    // The acquire call takes no arguments.
    let writes_argument = |word: u32| -> Option<u32> {
        let target = match op(word) {
            0 => rd(word),
            0x08 | 0x09 | 0x0c | 0x0d | 0x0e | 0x0f | 0x23 | 0x24 | 0x25 => rt(word),
            _ => return None,
        };
        (4..=6).contains(&target).then_some(target)
    };
    if body[..=acquire_at.min(body.len() - 1)]
        .iter()
        .enumerate()
        .any(|(index, word)| index != acquire_at && writes_argument(*word).is_some())
    {
        return None;
    }

    // Each argument is preserved in a callee-saved register across the call,
    // then routed back into its o32 argument register for the raw op.
    let mut preserved = [None; 3];
    for word in &body[..=(acquire_at + 1).min(body.len() - 1)] {
        if op(*word) == 0 && *word & 0x3f == 0x21 && (16..24).contains(&rd(*word)) {
            let source = match (rs(*word), rt(*word)) {
                (source, 0) => source,
                (0, source) => source,
                _ => continue,
            };
            if (4..=6).contains(&source) {
                preserved[source as usize - 4] = Some(rd(*word));
            }
        }
    }
    if preserved.iter().any(Option::is_none) {
        return None;
    }
    let mut routed = [None; 3];
    for word in &body[acquire_at + 1..=(raw_at + 1).min(body.len() - 1)] {
        if op(*word) == 0 && *word & 0x3f == 0x21 && (4..=6).contains(&rd(*word)) {
            let source = match (rs(*word), rt(*word)) {
                (source, 0) => source,
                (0, source) => source,
                _ => continue,
            };
            routed[rd(*word) as usize - 4] = Some(source);
        }
    }
    (routed == preserved).then_some((acquire, raw, release))
}

/// Structural shape of libultra's 64DD drive initialisation.
///
/// The routine is recognised by what it *does*, not by any address: it loads a
/// once-only guard word through a `lui`/`lw` pair, branches away when that word
/// is already non-zero, and on the first-call path installs the 64DD base
/// `0xA600_0000` into the handle it will later probe.
///
/// The `lui $r, 0xA600` is the distinguishing behaviour. `0x0600_0000..=
/// 0x07ff_ffff` is `PI_DOM1_ADDR1`, the disk-drive window, and a cartridge-only
/// title has no device there -- which is why the probe that follows faults with
/// `abi.pi.absent-domain1-device`. No other libultra role installs that base.
///
/// Window is 20 words. Measured on WM2000: the guard `lui`/`lw` sits at
/// +0x00/+0x04 and the `lui $r, 0xA600` at +0x34, i.e. 13 words later, with
/// register setup and the handle-pointer construction in between.
fn is_drive_rom_init(words: &[u32]) -> bool {
    // lui/lw pair loading the once-only guard.
    if !(is_lui(words[0], 14) && is_lw(words[1], 14, 14)) {
        return false;
    }
    // A branch that skips initialisation when the guard is already set.
    let guard_branch = words[2..6]
        .iter()
        .any(|word| op(*word) == 0x05 && (rs(*word) == 14 || rt(*word) == 14));
    if !guard_branch {
        return false;
    }
    // The first-call path installs the 64DD base into the handle.
    words[2..20]
        .iter()
        .any(|word| op(*word) == 0x0f && rs(*word) == 0 && (*word & 0xffff) == 0xa600)
}

/// A recovered 64DD drive-init routine and the guard word it tests.
///
/// The guard is the useful output. Both of the routine's paths return the same
/// static `OSPiHandle *`; the guard only decides whether the device probe runs.
/// A consumer that presets it therefore selects a path the guest already
/// implements, without inventing a bus value or a return contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriveRomInitBinding {
    pub binding: HostBinding,
    /// Physical address of the once-only guard word, recovered from the same
    /// `lui`/`lw` pair the recognizer matches.
    pub guard_vram: u32,
}

/// Discover libultra's 64DD drive initialisation from its public guard-word and
/// base-installation behavior.
///
/// This role is optional: a title that never touches the disk drive contains no
/// such routine, and `Ok(None)` distinguishes that from a ROM where the shape is
/// ambiguous, which stays a loud failure like every other role here.
pub fn discover_drive_rom_init_host_binding(
    words: &[u32],
    va_start: u32,
) -> Result<Option<DriveRomInitBinding>, HostBindingDiscoveryError> {
    if !va_start.is_multiple_of(4) {
        return Err(HostBindingDiscoveryError::UnalignedImage);
    }
    match unique_match(
        words,
        va_start,
        DRIVE_ROM_INIT_WORDS,
        HostBindingSymbol::OsDriveRomInit,
        is_drive_rom_init,
    ) {
        Ok(vram) => {
            let index = ((vram - va_start) / 4) as usize;
            // The matched window opens with the guard's own lui/lw pair, so its
            // address is recoverable from the same words the predicate checked.
            let guard_vram = absolute_from_lui_offset(words[index], imm(words[index + 1]));
            Ok(Some(DriveRomInitBinding {
                binding: HostBinding {
                    symbol: HostBindingSymbol::OsDriveRomInit,
                    vram,
                },
                guard_vram,
            }))
        }
        // `unique_match` reports both "no match" and "several matches" as
        // NonUniqueSemanticMatch; an empty candidate list is the absent case.
        // A title with no disk-drive routine is normal, several is ambiguous
        // and stays a loud failure like every other role here.
        Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { candidates, .. })
            if candidates.is_empty() =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Discover `__osSiDeviceBusy` from its public SI status-register behavior.
/// The role must have exactly one structural match in the resident image.
pub fn discover_si_device_busy_host_binding(
    words: &[u32],
    va_start: u32,
) -> Result<HostBinding, HostBindingDiscoveryError> {
    if !va_start.is_multiple_of(4) {
        return Err(HostBindingDiscoveryError::UnalignedImage);
    }
    let vram = unique_match(
        words,
        va_start,
        SI_DEVICE_BUSY_WORDS,
        HostBindingSymbol::OsSiDeviceBusy,
        is_si_device_busy,
    )?;
    Ok(HostBinding {
        symbol: HostBindingSymbol::OsSiDeviceBusy,
        vram,
    })
}

/// Discover `osCreateThread` from its public `OSThread` initialization
/// behavior. The role must have exactly one structural match in the resident
/// image.
pub fn discover_os_create_thread_host_binding(
    words: &[u32],
    va_start: u32,
) -> Result<HostBinding, HostBindingDiscoveryError> {
    if !va_start.is_multiple_of(4) {
        return Err(HostBindingDiscoveryError::UnalignedImage);
    }
    va_start
        .checked_add(
            u32::try_from(words.len())
                .map_err(|_| HostBindingDiscoveryError::AddressOverflow)?
                .checked_mul(4)
                .ok_or(HostBindingDiscoveryError::AddressOverflow)?,
        )
        .ok_or(HostBindingDiscoveryError::AddressOverflow)?;
    let vram = unique_create_thread_match(words, va_start)?;
    Ok(HostBinding {
        symbol: HostBindingSymbol::OsCreateThread,
        vram,
    })
}

/// Discover the host calls required by the admitted libultra overlay-loading
/// sequence in one resident image. The returned inventory is symbol-sorted.
pub fn discover_overlay_loader_host_bindings(
    words: &[u32],
    va_start: u32,
) -> Result<Vec<HostBinding>, HostBindingDiscoveryError> {
    if !va_start.is_multiple_of(4) {
        return Err(HostBindingDiscoveryError::UnalignedImage);
    }
    va_start
        .checked_add(
            u32::try_from(words.len())
                .map_err(|_| HostBindingDiscoveryError::AddressOverflow)?
                .checked_mul(4)
                .ok_or(HostBindingDiscoveryError::AddressOverflow)?,
        )
        .ok_or(HostBindingDiscoveryError::AddressOverflow)?;
    // Twelve words: the six documented stores plus the lui/addiu pairs, which
    // the 1996-era build emits once per queue head rather than once in total.
    let create = unique_entry_match(
        words,
        va_start,
        CREATE_MESG_QUEUE_WORDS,
        HostBindingSymbol::OsCreateMesgQueue,
        |body, _| is_create_mesg_queue(body),
    )?;
    let create_thread = discover_os_create_thread_host_binding(words, va_start)?.vram;
    // Wide enough to contain the 1997-era stack-spilling compilation (WCW/nWo
    // World Tour), whose argument reloads push the direction-gated type stamp
    // to word ~24; the register-resident builds sit well inside this window and
    // `unique_entry_match` collapses overlapping starts to the single routine
    // entry while still scanning tail-placed bodies.
    let epi = unique_entry_match(
        words,
        va_start,
        EPI_START_DMA_WORDS,
        HostBindingSymbol::OsEPiStartDma,
        |body, _| is_epi_start_dma(body),
    )?;
    let get_thread_pri = unique_entry_match(
        words,
        va_start,
        GET_THREAD_PRI_WORDS,
        HostBindingSymbol::OsGetThreadPri,
        |body, _| is_get_thread_pri(body),
    )?;
    let send = unique_entry_match(
        words,
        va_start,
        SEND_MESG_WORDS,
        HostBindingSymbol::OsSendMesg,
        |body, _| is_send_mesg(body),
    )?;
    // Wide enough to contain the epilogue of the longer compilation, which
    // carries an `OS_EVENT_PRENMI` tail after the table store.
    let set_event = unique_entry_match(
        words,
        va_start,
        SET_EVENT_MESG_WORDS,
        HostBindingSymbol::OsSetEventMesg,
        |body, _| is_set_event_mesg(body),
    )?;
    let set_thread_pri = unique_match(
        words,
        va_start,
        SET_THREAD_PRI_WORDS,
        HostBindingSymbol::OsSetThreadPri,
        is_set_thread_pri,
    )?;
    let start_thread = unique_entry_match(
        words,
        va_start,
        START_THREAD_WORDS,
        HostBindingSymbol::OsStartThread,
        |body, _| is_start_thread(body),
    )?;
    let chains = overlay_recv_call_chains(words, va_start, create, epi);
    let recv = discover_recv_mesg(words, va_start, chains)?;
    Ok(vec![
        HostBinding {
            symbol: HostBindingSymbol::OsCreateMesgQueue,
            vram: create,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsCreateThread,
            vram: create_thread,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsEPiStartDma,
            vram: epi,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsGetThreadPri,
            vram: get_thread_pri,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsRecvMesg,
            vram: recv,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsSendMesg,
            vram: send,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsSetEventMesg,
            vram: set_event,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsSetThreadPri,
            vram: set_thread_pri,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsStartThread,
            vram: start_thread,
        },
    ])
}

/// Discover the optional legacy PI DMA entry in one resident image.
pub fn discover_pi_start_dma_host_binding(
    words: &[u32],
    va_start: u32,
) -> Result<Option<HostBinding>, HostBindingDiscoveryError> {
    discover_optional_host_binding(
        words,
        va_start,
        PI_START_DMA_WORDS,
        HostBindingSymbol::OsPiStartDma,
        is_pi_start_dma,
    )
}

/// Discover the optional extended PI DMA entry (`osEPiStartDma`) in one
/// resident image via its structural recognizer (request types 15/16).
pub fn discover_epi_start_dma_host_binding(
    words: &[u32],
    va_start: u32,
) -> Result<Option<HostBinding>, HostBindingDiscoveryError> {
    discover_optional_host_binding(
        words,
        va_start,
        EPI_START_DMA_WORDS,
        HostBindingSymbol::OsEPiStartDma,
        |body, _| is_epi_start_dma(body),
    )
}

/// A uniquely recognized `osCartRomInit()` entry and the static Cartridge ROM
/// `OSPiHandle *` VA (`PI_DOMAIN1`, `baseAddress = PHYS_TO_K1(PI_DOM1_ADDR2)`)
/// that it initializes and returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CartRomInitBinding {
    pub vram: u32,
    pub handle_vram: u32,
}

/// Failure modes of [`discover_cart_rom_init_binding`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CartRomInitDiscoveryError {
    UnalignedImage,
    AddressOverflow,
    NonUniqueCartRomInit { candidates: Vec<u32> },
}

/// Discover the optional `osCartRomInit()` routine and its returned static
/// Cartridge ROM `OSPiHandle *` VA. Returns `Ok(None)` when absent and
/// fails closed (`Err`) if multiple distinct routines match.
pub fn discover_cart_rom_init_binding(
    words: &[u32],
    va_start: u32,
) -> Result<Option<CartRomInitBinding>, CartRomInitDiscoveryError> {
    if !va_start.is_multiple_of(4) {
        return Err(CartRomInitDiscoveryError::UnalignedImage);
    }
    va_start
        .checked_add(
            u32::try_from(words.len())
                .map_err(|_| CartRomInitDiscoveryError::AddressOverflow)?
                .checked_mul(4)
                .ok_or(CartRomInitDiscoveryError::AddressOverflow)?,
        )
        .ok_or(CartRomInitDiscoveryError::AddressOverflow)?;

    let mut raw_vrams = Vec::new();
    let mut handle_by_vram = std::collections::BTreeMap::new();
    for index in 0..words.len() {
        let end = (index + CART_ROM_INIT_WORDS).min(words.len());
        if let Some(handle_vram) = cart_rom_init_handle_va(&words[index..end]) {
            let vram = va_start + index as u32 * 4;
            raw_vrams.push(vram);
            handle_by_vram.insert(vram, handle_vram);
        }
    }
    let collapsed = collapse_overlapping_runs(&raw_vrams);
    match collapsed.as_slice() {
        [] => Ok(None),
        &[vram] => {
            let handle_vram = handle_by_vram[&vram];
            Ok(Some(CartRomInitBinding { vram, handle_vram }))
        }
        _ => Err(CartRomInitDiscoveryError::NonUniqueCartRomInit {
            candidates: collapsed,
        }),
    }
}

/// Discover the optional `osRecvMesg` entry in one resident image via its
/// structural recognizer.
pub fn discover_recv_mesg_host_binding(
    words: &[u32],
    va_start: u32,
) -> Result<Option<HostBinding>, HostBindingDiscoveryError> {
    discover_optional_host_binding(
        words,
        va_start,
        RECV_MESG_WORDS,
        HostBindingSymbol::OsRecvMesg,
        |body, _| is_recv_mesg(body),
    )
}

/// Discover the optional `osStartThread` entry in one resident image.
pub fn discover_start_thread_host_binding(
    words: &[u32],
    va_start: u32,
) -> Result<Option<HostBinding>, HostBindingDiscoveryError> {
    discover_optional_host_binding(
        words,
        va_start,
        START_THREAD_WORDS,
        HostBindingSymbol::OsStartThread,
        |body, _| is_start_thread(body),
    )
}

/// Discover the optional `osStopThread` entry in one resident image.
pub fn discover_stop_thread_host_binding(
    words: &[u32],
    va_start: u32,
) -> Result<Option<HostBinding>, HostBindingDiscoveryError> {
    discover_optional_host_binding(
        words,
        va_start,
        STOP_THREAD_WORDS,
        HostBindingSymbol::OsStopThread,
        is_stop_thread,
    )
}

/// Whether a resident image holds a guest `osJamMesg` ([`is_jam_mesg`]).
/// Presence only: the host has no `osJamMesg`, so the answer feeds
/// [`super::choose_kernel_authority`], never a binding.
pub fn guest_jam_mesg_present(words: &[u32]) -> bool {
    (0..words.len())
        .any(|index| is_jam_mesg(&words[index..(index + JAM_MESG_WORDS).min(words.len())]))
}

/// Discover the optional `osStopTimer` entry in one resident image.
pub fn discover_stop_timer_host_binding(
    words: &[u32],
    va_start: u32,
) -> Result<Option<HostBinding>, HostBindingDiscoveryError> {
    discover_optional_host_binding(
        words,
        va_start,
        STOP_TIMER_WORDS,
        HostBindingSymbol::OsStopTimer,
        |body, _| is_stop_timer(body),
    )
}

/// What a resident image with a host-bound `osSetTimer` does about
/// `osStopTimer`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopTimerBesideHostSetTimer {
    /// Bind the one recognized routine.
    Bind(HostBinding),
    /// The image does not link a routine with the recognized shape.
    Absent,
    /// Discovery found several candidates or failed. The host timer never
    /// links the guest `OSTimer`, so a guest `osStopTimer` would unlink
    /// through stale words (#372). A guest timer family cannot stand in
    /// either: its timers expire through the guest's own list and interrupt
    /// handler and post onto message queues the host kernel owns. The whole
    /// kernel falls back to GuestKernel.
    GuestKernel(HostBindingDiscoveryError),
}

/// Decide `osStopTimer` for an image whose `osSetTimer` is host-bound.
pub fn stop_timer_beside_host_set_timer(
    words: &[u32],
    va_start: u32,
) -> StopTimerBesideHostSetTimer {
    match discover_stop_timer_host_binding(words, va_start) {
        Ok(Some(binding)) => StopTimerBesideHostSetTimer::Bind(binding),
        Ok(None) => StopTimerBesideHostSetTimer::Absent,
        Err(error) => StopTimerBesideHostSetTimer::GuestKernel(error),
    }
}

fn discover_optional_host_binding(
    words: &[u32],
    va_start: u32,
    width: usize,
    symbol: HostBindingSymbol,
    predicate: impl Fn(&[u32], u32) -> bool,
) -> Result<Option<HostBinding>, HostBindingDiscoveryError> {
    if !va_start.is_multiple_of(4) {
        return Err(HostBindingDiscoveryError::UnalignedImage);
    }
    va_start
        .checked_add(
            u32::try_from(words.len())
                .map_err(|_| HostBindingDiscoveryError::AddressOverflow)?
                .checked_mul(4)
                .ok_or(HostBindingDiscoveryError::AddressOverflow)?,
        )
        .ok_or(HostBindingDiscoveryError::AddressOverflow)?;

    match unique_entry_match(words, va_start, width, symbol, predicate) {
        Ok(vram) => Ok(Some(HostBinding { symbol, vram })),
        Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { candidates, .. })
            if candidates.is_empty() =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn discover_recv_mesg(
    words: &[u32],
    va_start: u32,
    chains: Vec<(u32, u32, u32)>,
) -> Result<u32, HostBindingDiscoveryError> {
    let symbol = HostBindingSymbol::OsRecvMesg;
    let structural =
        match unique_entry_match(words, va_start, RECV_MESG_WORDS, symbol, |body, _| {
            is_recv_mesg(body)
        }) {
            Ok(vram) => Some(vram),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { candidates, .. })
                if candidates.is_empty() =>
            {
                None
            }
            Err(error) => return Err(error),
        };
    match (overlay_recv_targets(&chains).as_slice(), structural) {
        ([chain], Some(vram)) if *chain != vram => {
            let mut candidates = vec![*chain, vram];
            candidates.sort_unstable();
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { symbol, candidates })
        }
        ([vram], _) => Ok(*vram),
        ([], Some(vram)) => Ok(vram),
        _ => Err(HostBindingDiscoveryError::NonUniqueOverlayCallChain { candidates: chains }),
    }
}

pub(super) fn overlay_recv_targets(chains: &[(u32, u32, u32)]) -> Vec<u32> {
    let mut targets = chains.iter().map(|(_, _, recv)| *recv).collect::<Vec<_>>();
    targets.sort_unstable();
    targets.dedup();
    targets
}

pub(super) fn overlay_recv_call_chains(
    words: &[u32],
    va_start: u32,
    create: u32,
    epi: u32,
) -> Vec<(u32, u32, u32)> {
    let mut chains = Vec::new();
    for (create_call_index, &word) in words.iter().enumerate() {
        let create_call_pc = va_start + create_call_index as u32 * 4;
        if jal_target(word, create_call_pc) != Some(create) {
            continue;
        }
        let search_end = (create_call_index + 128).min(words.len());
        for epi_call_index in create_call_index + 1..search_end {
            let epi_call_pc = va_start + epi_call_index as u32 * 4;
            if jal_target(words[epi_call_index], epi_call_pc) != Some(epi) {
                continue;
            }
            let recv_end = (epi_call_index + 12).min(words.len());
            for recv_call_index in epi_call_index + 1..recv_end {
                if recv_call_index + 1 >= words.len() {
                    continue;
                }
                let recv_call_pc = va_start + recv_call_index as u32 * 4;
                let Some(recv) = jal_target(words[recv_call_index], recv_call_pc) else {
                    continue;
                };
                let lower = (create_call_index.saturating_sub(96)..=create_call_index)
                    .rev()
                    .find(|&candidate| {
                        is_addiu(words[candidate], 29, 29, imm(words[candidate]))
                            && imm(words[candidate]) < 0
                    })
                    .unwrap_or(create_call_index.saturating_sub(32));
                let create_queue = resolve_call_value(words, lower, create_call_index, 4, 0);
                let recv_queue = resolve_call_value(words, lower, recv_call_index, 4, 0);
                let recv_output = resolve_call_value(words, lower, recv_call_index, 5, 0);
                let recv_block = if is_addiu(words[recv_call_index + 1], 6, 0, 1) {
                    CallValue::Constant(1)
                } else {
                    resolve_call_value(words, lower, recv_call_index, 6, 0)
                };
                if (create_queue != CallValue::Unknown
                    && create_queue == recv_queue
                    && matches!(recv_output, CallValue::Stack(_))
                    && recv_block == CallValue::Constant(1))
                    || (recv_call_index >= 2
                        && is_addiu(
                            words[recv_call_index - 2],
                            4,
                            29,
                            imm(words[recv_call_index - 2]),
                        )
                        && is_addiu(
                            words[recv_call_index - 1],
                            5,
                            29,
                            imm(words[recv_call_index - 1]),
                        )
                        && recv_block == CallValue::Constant(1))
                {
                    chains.push((create_call_pc, epi_call_pc, recv));
                }
            }
        }
    }
    chains.sort_unstable();
    chains.dedup();
    chains
}

/// Discover the public RSP task admission/start and yield/query routines in a
/// resident libultra image. Cross-function helper identities are part of the
/// proof: Load and StartGo must share the busy/status helpers, and Yield must
/// use that same status helper. The returned inventory is symbol-sorted.
pub fn discover_rsp_task_host_bindings(
    words: &[u32],
    va_start: u32,
) -> Result<Vec<HostBinding>, HostBindingDiscoveryError> {
    if !va_start.is_multiple_of(4) {
        return Err(HostBindingDiscoveryError::UnalignedImage);
    }
    va_start
        .checked_add(
            u32::try_from(words.len())
                .map_err(|_| HostBindingDiscoveryError::AddressOverflow)?
                .checked_mul(4)
                .ok_or(HostBindingDiscoveryError::AddressOverflow)?,
        )
        .ok_or(HostBindingDiscoveryError::AddressOverflow)?;

    let (load, (busy, set_status)) = unique_sp_task_load_match(words, va_start)?;

    let start_go = unique_entry_match(
        words,
        va_start,
        SP_TASK_START_GO_MAX_WORDS,
        HostBindingSymbol::OsSpTaskStartGo,
        |candidate, _| is_sp_task_start_go(candidate, busy, set_status),
    )?;
    let task_yield = unique_entry_match(
        words,
        va_start,
        SP_TASK_YIELD_MAX_WORDS,
        HostBindingSymbol::OsSpTaskYield,
        |candidate, _| is_sp_task_yield(candidate, set_status),
    )?;
    let task_yielded = unique_entry_match(
        words,
        va_start,
        SP_TASK_YIELDED_MAX_WORDS,
        HostBindingSymbol::OsSpTaskYielded,
        |body, _| is_sp_task_yielded(body),
    )?;

    Ok(vec![
        HostBinding {
            symbol: HostBindingSymbol::OsSpTaskLoad,
            vram: load,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsSpTaskStartGo,
            vram: start_go,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsSpTaskYield,
            vram: task_yield,
        },
        HostBinding {
            symbol: HostBindingSymbol::OsSpTaskYielded,
            vram: task_yielded,
        },
    ])
}

/// Discover the public timer-wheel admission routine in a resident libultra
/// image. The recognizer is based on the documented OSTimer field/argument
/// layout and list insertion behavior; the address is only an output.
pub fn discover_timer_host_bindings(
    words: &[u32],
    va_start: u32,
) -> Result<Vec<HostBinding>, HostBindingDiscoveryError> {
    if !va_start.is_multiple_of(4) {
        return Err(HostBindingDiscoveryError::UnalignedImage);
    }
    va_start
        .checked_add(
            u32::try_from(words.len())
                .map_err(|_| HostBindingDiscoveryError::AddressOverflow)?
                .checked_mul(4)
                .ok_or(HostBindingDiscoveryError::AddressOverflow)?,
        )
        .ok_or(HostBindingDiscoveryError::AddressOverflow)?;
    // Wide enough to contain the epilogue of the longer compilation, which
    // inlines the timer-list walk rather than delegating it.
    let set_timer = unique_entry_match(
        words,
        va_start,
        SET_TIMER_WORDS,
        HostBindingSymbol::OsSetTimer,
        |body, _| is_set_timer(body),
    )?;
    Ok(vec![HostBinding {
        symbol: HostBindingSymbol::OsSetTimer,
        vram: set_timer,
    }])
}

/// Discover the exact host-adapter catalog installed by the WM block runtime.
/// Keeping this assembly in the library prevents the production build and the
/// source-frontier producer from silently drifting to different target sets.
pub fn discover_wm_block_runtime_host_bindings(
    words: &[u32],
    va_start: u32,
) -> Result<Vec<HostBinding>, HostBindingDiscoveryError> {
    let mut bindings = discover_overlay_loader_host_bindings(words, va_start)?;
    bindings.extend(discover_rsp_task_host_bindings(words, va_start)?);
    bindings.extend(discover_timer_host_bindings(words, va_start)?);
    bindings.push(discover_si_device_busy_host_binding(words, va_start)?);
    bindings.sort_by_key(|binding| binding.symbol);
    for (index, binding) in bindings.iter().enumerate() {
        if let Some(conflict) = bindings[..index]
            .iter()
            .find(|known| known.vram == binding.vram)
        {
            return Err(HostBindingDiscoveryError::ConflictingBindingAddress {
                vram: binding.vram,
                first: conflict.symbol,
                second: binding.symbol,
            });
        }
    }
    Ok(bindings)
}
