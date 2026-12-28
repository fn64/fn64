//! Attributed host access to guest memory, for code outside the guest.
//!
//! # Why this exists
//!
//! Every guest store already declares itself to the canonical mutation
//! journal: `Rdram::store_w` and friends call `notify_cpu_instruction_store`,
//! PI DMA calls `notify_pi_dma_write`, the renderer calls
//! `notify_rdp_renderer_write`. Host-side code had no such path. The only way
//! to write guest memory from outside a recompiled function was
//! `Rdram::as_mut_slice`, which declares nothing -- so bytes written that way
//! are invisible to the journal until the next dispatch trips
//! "unjournaled executable mutation" naming an address and no writer.
//!
//! That made the honest answer to "can a mod read or write guest memory?"
//! *"only by punching a hole in the firewall"*. This is the hole-free answer:
//! writes go through [`WriterChannel::HostAbi`], the same channel the ABI's own
//! host adapters use, inside a child transaction that reconciles the watched
//! ranges on commit.
//!
//! This ADDS no authority. It routes host writes onto the declared path that
//! already existed, which is why it needs no new `WriterChannel` variant --
//! the eight-variant denominator is deliberately fixed.

use super::execution::CatalogNestedWriterTransactionV1;
use crate::with_host;
use fn64_runtime::RdramAddr;

/// Read `len` bytes of guest physical RDRAM in guest byte order.
///
/// Reads need no attribution -- the journal only cares about mutation -- so
/// this is a plain checked copy. Returns `None` when no recompiled program is
/// live or the interval leaves registered RDRAM.
pub fn read_guest_physical(physical_start: u32, len: u32) -> Option<Vec<u8>> {
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    if rdram.is_null() {
        return None;
    }
    let physical_end = physical_start.checked_add(len)?;
    if physical_end as usize > rdram_len {
        return None;
    }
    if len > 0 && crate::task_dispatch::has_gpu_resident_ranges() {
        if let Ok(range) = fn64_render::ir::PhysicalRange::try_new(physical_start, physical_end) {
            let _ = crate::task_dispatch::sync_gpu_resident_rdram_range(range);
        }
    }
    // SAFETY: the process RDRAM allocation is stable for the run, and this
    // borrow ends before returning. The bounds are checked immediately above.
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    let mut bytes = vec![0u8; len as usize];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = unsafe { storage.read_u8(RdramAddr::from_offset(physical_start + index as u32)) };
    }
    Some(bytes)
}

/// Write `bytes` to guest physical RDRAM, declared as [`WriterChannel::HostAbi`].
///
/// The write is bracketed by a child writer transaction, so the canonical
/// mutation journal sees a declaration covering exactly the bytes written. If
/// they land in a watched executable range the journal records the mutation
/// with its writer attributed, instead of discovering an anonymous change at
/// the next dispatch.
///
/// Returns `false` when no recompiled program is live or the interval leaves
/// registered RDRAM; in neither case is anything written.
///
/// [`WriterChannel::HostAbi`]: fn64_cpu_runtime::WriterChannel::HostAbi
pub fn write_guest_physical(physical_start: u32, bytes: &[u8]) -> bool {
    // Public callers are outside the audited post-yield executor queue-mirror
    // seam, so invalidate `POST_YIELD_EXECUTOR_CLEAN` and run the full commit.
    super::clean_handoff::set_post_yield_executor_clean(false);
    write_guest_physical_inner(physical_start, bytes, false)
}

/// Crate-internal entry point wired exclusively to
/// `Executor::set_queue_mirror_publisher`.
///
/// Unlike public [`write_guest_physical`], this publisher runs inside the
/// closed post-yield executor step immediately after a canonical coroutine
/// yield checkpoint proved watched RDRAM clean, so it may diff only the exact
/// mirrored span `[physical_start, physical_end)` while
/// `POST_YIELD_EXECUTOR_CLEAN` is armed.
pub(crate) fn write_guest_physical_from_executor_queue_mirror(
    physical_start: u32,
    bytes: &[u8],
) -> bool {
    write_guest_physical_inner(physical_start, bytes, true)
}

fn write_guest_physical_inner(
    physical_start: u32,
    bytes: &[u8],
    allow_post_yield_span_only: bool,
) -> bool {
    let len = match u32::try_from(bytes.len()) {
        Ok(len) => len,
        Err(_) => return false,
    };
    let Some(physical_end) = physical_start.checked_add(len) else {
        return false;
    };
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    if rdram.is_null() {
        return false;
    }
    if physical_end as usize > rdram_len {
        return false;
    }
    if len == 0 {
        return true;
    }
    if !allow_post_yield_span_only && crate::task_dispatch::has_gpu_resident_ranges() {
        if let Ok(range) = fn64_render::ir::PhysicalRange::try_new(physical_start, physical_end) {
            crate::task_dispatch::sync_and_invalidate_gpu_resident_rdram_range(range);
        }
    }

    let live = with_host(|host| host.canonical_recompiled_program.clone());
    super::clean_handoff::clear_host_tx_hints();

    // SAFETY: as in `read_guest_physical`; bounds checked above, and the
    // borrow does not outlive this call.
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };

    // Without a live canonical program there is no journal to declare to, and
    // the write is just a memory poke. With one, the transaction is what makes
    // the bytes attributable.
    let Some(live) = live else {
        for (index, &byte) in bytes.iter().enumerate() {
            unsafe {
                storage.write_u8(RdramAddr::from_offset(physical_start + index as u32), byte)
            };
        }
        return true;
    };

    let post_yield_clean =
        allow_post_yield_span_only && super::clean_handoff::is_post_yield_executor_clean();
    let transaction = match live.mutation_state.as_ref() {
        Some(state) => {
            let transaction_id = state.borrow_mut().begin_child_transaction();
            CatalogNestedWriterTransactionV1::for_host_memory_api(live.clone(), transaction_id)
        }
        None => CatalogNestedWriterTransactionV1::inert(),
    };
    for (index, &byte) in bytes.iter().enumerate() {
        unsafe { storage.write_u8(RdramAddr::from_offset(physical_start + index as u32), byte) };
    }
    fn64_cpu_runtime::notify_host_abi_write(physical_start, len);
    // Commit against the view, not just the byte reader: the view lets the
    // changed-byte scan run one `memcmp` per watched range instead of
    // rebuilding the whole watched region a byte at a time. See
    // `commit_with_optional_view`.
    //
    // When called from `Executor::mirror_queue_to_rdram` immediately after a
    // canonical coroutine yield boundary just proved watched RDRAM clean, only
    // `[physical_start, physical_end)` was written since. Diff that exact span
    // instead of rescanning all promoted hot pages; debug builds cross-check
    // against a barrier-free full scan.
    //
    // SAFETY: as for `storage` above -- `rdram` is non-null and `rdram_len` is
    // the registered length of that one allocation, both checked at the top of
    // this function, and the guard does not outlive this call.
    let rdram_guard = unsafe { crate::rdram_view::ProcessRdram::new(rdram, rdram_len) };
    let view = rdram_guard.view();
    if post_yield_clean {
        let reused_changed = live.mutation_state.as_ref().and_then(|state| {
            state
                .borrow()
                .changed_ranges_in_spans(&view, &[(physical_start, physical_end)])
        });
        let read = |physical| unsafe { storage.read_u8(RdramAddr::from_offset(physical)) };
        // `changed_ranges_in_spans` never touches the barrier, so the scanning
        // form still makes this boundary's one consuming read.
        match reused_changed {
            Some(changed) => transaction.commit_with_reused_changed(read, &view, changed),
            None => transaction.commit_with_optional_view(read, Some(&view)),
        }
    } else {
        transaction.commit_with_optional_view(
            |physical| unsafe { storage.read_u8(RdramAddr::from_offset(physical)) },
            Some(&view),
        );
    }
    true
}

/// Declare guest bytes an ABI adapter has ALREADY written, with the full
/// journal protocol.
///
/// [`write_guest_physical`] is for callers that want this module to perform the
/// write. The ABI's own save adapters cannot use it: they write through
/// `RdramPtr`, whose `write_u8`/`write_u32` apply the native-word lane swizzle
/// that guest `MEM_BU`/`MEM_W` reads expect, while this module writes flat
/// physical bytes. Routing them through the flat path would silently reorder
/// every save transfer.
///
/// So they keep their own writes and call this instead, which supplies the part
/// they were missing. `notify_host_abi_write` alone only ENQUEUES an attributed
/// event onto `PENDING_ATTRIBUTED_EXECUTABLE_WRITES`; something must then drain
/// it. Every other declaring writer brackets the notify in a child transaction
/// that commits (see the scheduler mirror at `execution.rs:815`), and an
/// undrained event trips "reached an ordering boundary with N uncommitted child
/// writer event(s)" at the next boundary.
///
/// `physical_start` is a physical RDRAM offset, matching
/// [`write_guest_physical`]. Returns `false` and declares nothing when no
/// recompiled program is live or the span leaves registered RDRAM.
pub fn declare_guest_physical_write(physical_start: u32, len: u32) -> bool {
    if len == 0 {
        return true;
    }
    let Some(physical_end) = physical_start.checked_add(len) else {
        return false;
    };
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    if rdram.is_null() || physical_end as usize > rdram_len {
        return false;
    }
    // Without a live canonical program there is no journal, and there is
    // nothing to declare to -- the bytes the caller wrote are just memory.
    let Some(live) = with_host(|host| host.canonical_recompiled_program.clone()) else {
        return true;
    };
    super::clean_handoff::set_post_yield_executor_clean(false);
    super::clean_handoff::clear_host_tx_hints();
    let transaction = match live.mutation_state.as_ref() {
        Some(state) => {
            let transaction_id = state.borrow_mut().begin_child_transaction();
            CatalogNestedWriterTransactionV1::for_host_memory_api(live.clone(), transaction_id)
        }
        None => CatalogNestedWriterTransactionV1::inert(),
    };
    fn64_cpu_runtime::notify_host_abi_write(physical_start, len);
    // SAFETY: `rdram` is non-null and `rdram_len` is the registered length of
    // that one allocation, both checked above; neither borrow outlives this
    // call. Same contract as `write_guest_physical`.
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    // SAFETY: same contract as `storage` immediately above.
    let rdram_guard = unsafe { crate::rdram_view::ProcessRdram::new(rdram, rdram_len) };
    let view = rdram_guard.view();
    transaction.commit_with_optional_view(
        |physical| unsafe { storage.read_u8(RdramAddr::from_offset(physical)) },
        Some(&view),
    );
    true
}
