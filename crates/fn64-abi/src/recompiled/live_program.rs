use super::*;

/// Scoped, fail-closed clean-boundary handoff tokens for `recomp-rs`.
///
/// Every token defaults to `false` / [`HostWriteBound::Unknown`] (fail-closed:
/// full barrier scan) and is armed ONLY by a boundary that has just proven
/// every watched byte equals the sealed baseline (`expected`), immediately
/// before a closed, audited sequence with zero arbitrary guest or host writes.
///
/// Every skip still asserts `!poisoned`, `sealed`, and `pending == 0`, and in
/// `#[cfg(debug_assertions)]` cross-checks against a barrier-free full scan so
/// any future write introduced into a supposed zero-write gap fails loudly in
/// tests without consuming barrier windows or altering hot-page promotion.
pub(crate) mod clean_handoff {
    use std::cell::Cell;

    /// What an explicitly audited Rust ABI shim guarantees about its RDRAM
    /// writes since the immediately preceding clean boundary.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum HostWriteBound {
        /// Default fail-closed state: any watched byte may have changed.
        Unknown,
        /// The audited shim wrote zero bytes to RDRAM.
        Unchanged,
        /// The audited shim wrote only within `[start, end)`.
        ExactRange(u32, u32),
    }

    thread_local! {
        /// Armed by `run_one_step` (when `commit_scheduler_running_thread_mirror`
        /// returns `true`) or by `invoke_catalog_block_host` (after
        /// `finish_host_abi_transaction` returns) immediately before entering
        /// `reconcile_before_dispatch` or the post-pre-yield checkpoint in
        /// `suspend_active_coroutine`.
        static PROVEN_CLEAN_FOR_NEXT_RECONCILE: Cell<bool> = const { Cell::new(false) };

        /// Armed immediately before `yielder.suspend` ONLY after a canonical
        /// boundary proved watched RDRAM clean, and cleared unconditionally on
        /// coroutine resume and on `run_one_step_with_thread_switch` exit.
        static POST_YIELD_EXECUTOR_CLEAN: Cell<bool> = const { Cell::new(false) };

        /// Active `HostCallCleanGuard` nesting depth. `HOST_TX_PREFIX_CLEAN`
        /// may only be armed while `HOST_CALL_DEPTH > 0`, structurally
        /// preventing non-host-call resumes (such as `HostInterruptAccepted`)
        /// from arming host-shim write hints.
        static HOST_CALL_DEPTH: Cell<u32> = const { Cell::new(0) };

        /// Armed by `invoke_catalog_block_host` after `begin_host_abi_transaction`
        /// (and on host-call resume from `mirror_guest_running_thread`),
        /// cleared on any nested writer, suspend, poison, or host-call exit.
        static HOST_TX_PREFIX_CLEAN: Cell<bool> = const { Cell::new(false) };

        /// Explicit write bound declared by an audited Rust ABI shim immediately
        /// before returning to `finish_host_abi_transaction`. Always reset to
        /// `Unknown` before entering any host function and after consumption.
        static HOST_CALL_WRITE_BOUND: Cell<HostWriteBound> = const { Cell::new(HostWriteBound::Unknown) };
    }

    /// Clear all clean-handoff state (called on poison, program install, etc.).
    pub(crate) fn clear_all() {
        PROVEN_CLEAN_FOR_NEXT_RECONCILE.with(|c| c.set(false));
        POST_YIELD_EXECUTOR_CLEAN.with(|c| c.set(false));
        HOST_CALL_DEPTH.with(|c| c.set(0));
        HOST_TX_PREFIX_CLEAN.with(|c| c.set(false));
        HOST_CALL_WRITE_BOUND.with(|c| c.set(HostWriteBound::Unknown));
    }

    /// Clear host-transaction prefix/bound state (called on any nested writer
    /// or non-audited suspend so an audited shim cannot span an unaudited write).
    pub(crate) fn clear_host_tx_hints() {
        HOST_TX_PREFIX_CLEAN.with(|c| c.set(false));
        HOST_CALL_WRITE_BOUND.with(|c| c.set(HostWriteBound::Unknown));
    }

    /// RAII guard for one `run_one_step` coroutine resume: arms
    /// `PROVEN_CLEAN_FOR_NEXT_RECONCILE` iff `mirrored_clean`, and always
    /// clears both step-scoped flags on return or unwind.
    pub(crate) struct StepCleanGuard;

    impl Drop for StepCleanGuard {
        fn drop(&mut self) {
            PROVEN_CLEAN_FOR_NEXT_RECONCILE.with(|c| c.set(false));
            POST_YIELD_EXECUTOR_CLEAN.with(|c| c.set(false));
        }
    }

    pub(crate) fn arm_for_step(mirrored_clean: bool) -> StepCleanGuard {
        PROVEN_CLEAN_FOR_NEXT_RECONCILE.with(|c| c.set(mirrored_clean));
        POST_YIELD_EXECUTOR_CLEAN.with(|c| c.set(false));
        StepCleanGuard
    }

    /// RAII guard for one `invoke_catalog_block_host` invocation: tracks host
    /// call scope, arms `HOST_TX_PREFIX_CLEAN` iff `started_clean`, resets
    /// `HOST_CALL_WRITE_BOUND` to `Unknown`, and clears both on exit or unwind.
    pub(crate) struct HostCallCleanGuard;

    impl Drop for HostCallCleanGuard {
        fn drop(&mut self) {
            HOST_CALL_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
            clear_host_tx_hints();
        }
    }

    pub(crate) fn arm_for_host_call(started_clean: bool) -> HostCallCleanGuard {
        PROVEN_CLEAN_FOR_NEXT_RECONCILE.with(|c| c.set(false));
        HOST_CALL_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        HOST_TX_PREFIX_CLEAN.with(|c| c.set(started_clean));
        HOST_CALL_WRITE_BOUND.with(|c| c.set(HostWriteBound::Unknown));
        HostCallCleanGuard
    }

    pub(crate) fn in_host_call() -> bool {
        HOST_CALL_DEPTH.with(|d| d.get() > 0)
    }

    #[cfg(test)]
    pub(crate) fn host_call_depth_for_test() -> u32 {
        HOST_CALL_DEPTH.with(Cell::get)
    }

    pub(crate) fn arm_proven_clean_for_next_reconcile() {
        PROVEN_CLEAN_FOR_NEXT_RECONCILE.with(|c| c.set(true));
    }

    pub(crate) fn clear_proven_clean_for_next_reconcile() {
        PROVEN_CLEAN_FOR_NEXT_RECONCILE.with(|c| c.set(false));
        if !in_host_call() {
            clear_host_tx_hints();
        }
    }

    pub(crate) fn take_proven_clean_for_next_reconcile() -> bool {
        PROVEN_CLEAN_FOR_NEXT_RECONCILE.with(|c| c.replace(false))
    }

    pub(crate) fn set_post_yield_executor_clean(clean: bool) {
        POST_YIELD_EXECUTOR_CLEAN.with(|c| c.set(clean));
    }

    pub(crate) fn is_post_yield_executor_clean() -> bool {
        POST_YIELD_EXECUTOR_CLEAN.with(Cell::get)
    }

    pub(crate) fn take_host_tx_prefix_clean() -> bool {
        HOST_TX_PREFIX_CLEAN.with(|c| c.replace(false))
    }

    pub(crate) fn set_host_tx_prefix_clean(clean: bool) {
        HOST_CALL_WRITE_BOUND.with(|c| c.set(HostWriteBound::Unknown));
        HOST_TX_PREFIX_CLEAN.with(|c| c.set(clean && in_host_call()));
    }

    /// Declare the exact RDRAM write bound for an audited Rust ABI shim.
    /// Honored ONLY if `HOST_TX_PREFIX_CLEAN` is currently true (proving no
    /// unaudited write occurred between the last clean boundary and this call).
    pub(crate) fn declare_audited_host_call_writes(bound: HostWriteBound) {
        let prefix_clean = HOST_TX_PREFIX_CLEAN.with(|c| c.replace(false));
        if prefix_clean {
            HOST_CALL_WRITE_BOUND.with(|c| c.set(bound));
        } else {
            HOST_CALL_WRITE_BOUND.with(|c| c.set(HostWriteBound::Unknown));
        }
    }

    pub(crate) fn take_host_call_write_bound() -> HostWriteBound {
        HOST_CALL_WRITE_BOUND.with(|c| c.replace(HostWriteBound::Unknown))
    }
}

/// Active executable-mutation journal policy at dispatch boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MutationJournalMode {
    /// Rely on write attribution + per-generation activation digests without
    /// re-scanning watched executable memory on every dispatch (default in
    /// play mode).
    FastAttribution,
    /// Run the continuous baseline comparison at every dispatch boundary
    /// (default in unit tests; explicit opt-in in play mode via
    /// `FN64_FAST_MUTATION_JOURNAL=0|false|no|off`).
    ContinuousSnapshot,
}

impl MutationJournalMode {
    pub(super) fn resolve(env_value: Option<&str>, default_mode: Self) -> Self {
        match env_value {
            None => default_mode,
            Some(raw) => {
                if matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                ) {
                    Self::FastAttribution
                } else {
                    Self::ContinuousSnapshot
                }
            }
        }
    }
}

const fn default_mutation_journal_mode() -> MutationJournalMode {
    #[cfg(not(test))]
    {
        MutationJournalMode::FastAttribution
    }
    #[cfg(test)]
    {
        MutationJournalMode::ContinuousSnapshot
    }
}

/// Whether the continuous executable-memory snapshot runs at every dispatch.
///
/// Defaults to [`MutationJournalMode::FastAttribution`] (continuous snapshot
/// off) in play mode (`#[cfg(not(test))]`) so write attribution + per-generation
/// activation digests run without paying whole-region `memcmp` scans at every
/// dispatch boundary. Set `FN64_FAST_MUTATION_JOURNAL=0` to force continuous
/// snapshot verification in play mode.
///
/// Latched once: a run must not change verification strength midway.
fn continuous_snapshot_enabled() -> bool {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let raw = crate::diag_env::diag_env("FN64_FAST_MUTATION_JOURNAL");
        MutationJournalMode::resolve(raw.as_deref(), default_mutation_journal_mode())
            == MutationJournalMode::ContinuousSnapshot
    })
}

/// Does the SCHEDULER-MIRROR reconcile ever catch anything?
///
/// The mirror site costs 8.43 ms per WM2000 render field (23.8%) and is a
/// candidate for gating. Gating it is only sound if it is genuinely redundant
/// with the dispatch-loop reconcile that runs at the same per-step rate -- and
/// "the two look alike" is a structural argument, which is exactly what rule 6a
/// exists to reject. Two checks are redundant only under the states that
/// ACTUALLY OCCUR, so this counts those states.
///
/// `FN64_MIRROR_RECONCILE_CENSUS=1`. Off by default and free when off: the call
/// site tests `enabled()` before doing the comparison it would otherwise skip.
///
/// **It reports DIRTY BOUNDARIES, which is the number that decides the
/// question.** A clean/dirty ratio alone cannot size what removal would save,
/// because `matches_view` clips to MMU-reported dirty pages -- a measured ~364x
/// optimization -- so "dirty" spans one page to four hundred. What matters for
/// SOUNDNESS, though, is simply whether `dirty` is ever nonzero: a mirror that
/// never once finds the region changed is catching nothing the gated site could
/// not, and gating it removes a comparison rather than a detector.
///
/// Armed separately from `FN64_MPROTECT_BARRIER_STATS` because that one counts
/// barrier ASKS across all sites; this one attributes outcomes to the mirror
/// alone, which is the site under consideration.
pub(super) mod mirror_reconcile_census {
    use std::sync::atomic::{AtomicU64, Ordering};

    static CLEAN: AtomicU64 = AtomicU64::new(0);
    static DIRTY: AtomicU64 = AtomicU64::new(0);

    pub(in crate::recompiled) fn enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            crate::diag_env::diag_env("FN64_MIRROR_RECONCILE_CENSUS").is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
        })
    }

    /// Running `(clean, dirty)` totals.
    ///
    /// Test-only: the at-exit reporter below reads the atomics directly, so
    /// the sole caller is `tests::mutation_state`'s census assertion. Left
    /// ungated it is dead code in every non-test build of the feature, which
    /// is a hard error under CI's `-D warnings` (5.3b).
    #[cfg(test)]
    pub(in crate::recompiled) fn running_totals() -> (u64, u64) {
        (CLEAN.load(Ordering::Relaxed), DIRTY.load(Ordering::Relaxed))
    }

    /// Record one mirror reconcile outcome.
    pub(in crate::recompiled) fn note(clean: bool) {
        arm_report();
        if clean {
            CLEAN.fetch_add(1, Ordering::Relaxed);
        } else {
            DIRTY.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Print at exit rather than from a harness `main`.
    ///
    /// `examples/wm2000-block-boot/src/main.rs` is hashed verbatim into
    /// `DISPATCH_SOURCE_SHA256`, so reporting from there would change the
    /// canonical program identity and invalidate the A/B. Same reasoning as
    /// `write_barrier::guard::stats::arm_report`.
    fn arm_report() {
        extern "C" fn at_exit() {
            let clean = CLEAN.load(Ordering::Relaxed);
            let dirty = DIRTY.load(Ordering::Relaxed);
            let total = clean + dirty;
            let share = |n: u64| {
                if total == 0 {
                    0.0
                } else {
                    100.0 * n as f64 / total as f64
                }
            };
            println!(
                "[mirror-reconcile] boundaries={total} clean={clean} ({:.4}%) \
                 dirty={dirty} ({:.4}%) -- dirty>0 means this site CAUGHT state \
                 and gating it is not a pure comparison removal",
                share(clean),
                share(dirty),
            );
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
        }
        static ARMED: std::sync::Once = std::sync::Once::new();
        ARMED.call_once(|| {
            extern "C" {
                fn atexit(f: extern "C" fn()) -> i32;
            }
            unsafe { atexit(at_exit) };
        });
    }
}

/// How many of the ascending, disjoint `ranges` end at or before `address`.
/// Looks at the first ones first.
fn count_ending_by(ranges: &[(u32, u32)], address: u32) -> usize {
    let ends_by = |range: &(u32, u32)| range.1 <= address;
    let (mut passed, mut step) = (0, 1);
    while ranges.get(passed + step - 1).is_some_and(ends_by) {
        passed += step;
        step *= 2;
    }
    let near = &ranges[passed..ranges.len().min(passed + step)];
    passed + near.partition_point(ends_by)
}

impl CanonicalExecutableMutationStateV1 {
    pub(super) fn new(ranges: &[(u32, u32)]) -> Self {
        assert!(
            !ranges.is_empty(),
            "canonical mutation state requires executable backing"
        );
        let mut watched = Vec::with_capacity(ranges.len());
        let mut previous_end = 0;
        for &(physical_start, physical_end) in ranges {
            assert!(
                physical_start < physical_end
                    && physical_end <= fn64_cpu_runtime::RDRAM_LEN as u32
                    && (watched.is_empty() || physical_start > previous_end),
                "canonical executable mutation range is invalid or non-canonical: [{physical_start:#010x}, {physical_end:#010x})"
            );
            watched.push(WatchedExecutableBytesV1 {
                physical_start,
                physical_end,
                expected: Vec::new(),
                expected_storage_order: Vec::new(),
                expected_page_tree: WatchedPageTreeV3::default(),
            });
            previous_end = physical_end;
        }
        let watched_ranges = watched
            .iter()
            .map(|range| (range.physical_start, range.physical_end))
            .collect::<Vec<_>>()
            .into();
        Self {
            watched,
            watched_ranges,
            pending_changed: Vec::new(),
            recycled: RefCell::new(Vec::new()),
            sealed: false,
            expected_sha256: None,
            entries: Vec::new(),
            evidence_omitted: false,
            journal_root_sha256: [0; 32],
            next_sequence: 0,
            next_transaction_id: 0,
            host_transactions: BTreeMap::new(),
            host_abi_writer_trace: None,
            next_child_transaction_id: 0,
            active_child_transaction: None,
            poison: None,
        }
    }

    pub(super) fn assert_not_poisoned(&self) {
        if let Some(reason) = &self.poison {
            recompiled_gap_panic(format!(
                "canonical executable mutation owner is poisoned: {reason}"
            ));
        }
    }

    pub(super) fn poison(&mut self, reason: String) {
        if self.poison.is_none() {
            self.poison = Some(reason);
        }
        // A poisoned state is one whose baseline can no longer be trusted, and
        // the barrier's whole claim is relative to that baseline. Drop the
        // recorded pages so every later boundary scans.
        clean_handoff::clear_all();
        crate::write_barrier::guard::invalidate();
    }

    pub(super) fn begin_child_transaction(&mut self) -> u64 {
        self.assert_not_poisoned();
        assert!(
            self.active_child_transaction.is_none(),
            "canonical executable mutation owner already has an active child writer transaction"
        );
        let id = self.next_child_transaction_id;
        self.next_child_transaction_id = self
            .next_child_transaction_id
            .checked_add(1)
            .expect("canonical child writer transaction id overflow");
        self.active_child_transaction = Some(id);
        id
    }

    pub(super) fn assert_active_child_transaction(&self, id: u64) {
        self.assert_not_poisoned();
        assert_eq!(
            self.active_child_transaction,
            Some(id),
            "canonical child writer transaction {id} is not the active owner"
        );
    }

    pub(super) fn finish_child_transaction(&mut self, id: u64) {
        self.assert_active_child_transaction(id);
        self.active_child_transaction = None;
    }

    pub(super) fn begin_host_transaction(
        &mut self,
        thread: ThreadId,
        target: GuestPc,
        resume: ExecutionKey,
    ) -> HostMutationTransactionTokenV1 {
        self.assert_not_poisoned();
        let transaction_id = self.next_transaction_id;
        self.next_transaction_id = self
            .next_transaction_id
            .checked_add(1)
            .expect("canonical host mutation transaction id overflow");
        let frame = OpenHostMutationTransactionEvidenceV1 {
            transaction_id,
            thread,
            target,
            resume,
        };
        self.host_transactions
            .entry(thread)
            .or_default()
            .push(frame);
        if let Some(trace) = &mut self.host_abi_writer_trace {
            trace.events.push(HostAbiWriterTraceEventV1::Started(frame));
        }
        HostMutationTransactionTokenV1 {
            transaction_id,
            thread,
        }
    }

    pub(super) fn active_host_transaction(
        &self,
        thread: ThreadId,
    ) -> Option<HostMutationTransactionTokenV1> {
        self.host_transactions
            .get(&thread)
            .and_then(|stack| stack.last())
            .map(|frame| HostMutationTransactionTokenV1 {
                transaction_id: frame.transaction_id,
                thread,
            })
    }

    fn assert_active_host_transaction(&self, token: HostMutationTransactionTokenV1) {
        self.assert_not_poisoned();
        let actual = self
            .active_host_transaction(token.thread)
            .unwrap_or_else(|| {
                recompiled_gap_panic(format!(
                    "host mutation transaction {} for thread {} is not active",
                    token.transaction_id, token.thread
                ))
            });
        if actual != token {
            recompiled_gap_panic(format!(
                "host mutation transaction stack mismatch for thread {}: expected top {}, received {}",
                token.thread, actual.transaction_id, token.transaction_id
            ));
        }
    }

    pub(super) fn finish_host_transaction(&mut self, token: HostMutationTransactionTokenV1) {
        self.assert_active_host_transaction(token);
        let stack = self
            .host_transactions
            .get_mut(&token.thread)
            .expect("active host transaction stack disappeared");
        let frame = stack.pop().expect("active host transaction stack is empty");
        assert_eq!(frame.transaction_id, token.transaction_id);
        if stack.is_empty() {
            self.host_transactions.remove(&token.thread);
        }
        if let Some(trace) = &mut self.host_abi_writer_trace {
            trace.events.push(HostAbiWriterTraceEventV1::Finished {
                transaction_id: token.transaction_id,
                thread: token.thread,
            });
        }
    }

    pub(super) fn record_host_abi_boundary(
        &mut self,
        token: HostMutationTransactionTokenV1,
        first_new_entry: usize,
    ) {
        self.assert_active_host_transaction(token);
        let journal_sequences = self.entries[first_new_entry..]
            .iter()
            .map(|entry| {
                assert!(
                    entry
                        .declared_writes
                        .iter()
                        .all(|declaration| declaration.channel == WriterChannel::HostAbi),
                    "Host ABI ordering boundary committed a non-HostAbi declaration"
                );
                entry.sequence
            })
            .collect();
        if let Some(trace) = &mut self.host_abi_writer_trace {
            trace.events.push(HostAbiWriterTraceEventV1::Boundary {
                transaction_id: token.transaction_id,
                thread: token.thread,
                journal_sequences,
            });
        }
    }

    pub(super) fn from_bootstrap(
        evidence: &BootstrapOrImportValidationEvidenceV1,
        storage: &[u8],
    ) -> Self {
        let ranges = evidence
            .watched_ranges
            .iter()
            .map(|range| (range.physical_start, range.physical_end))
            .collect::<Vec<_>>();
        assert_eq!(
            watched_bytes_sha256(storage, &ranges),
            evidence.watched_sha256,
            "validated bootstrap watched bytes changed before journal initialization"
        );
        let mut state = Self::new(&ranges);
        state.seal_with(|_| 0);
        let view = fn64_runtime::RdramView::from_storage(storage);
        let snapshot = state.read_snapshot_from_view(&view);
        let events = evidence
            .publications
            .iter()
            .map(|publication| GuestWriteEvent::Range {
                channel: WriterChannel::BootstrapOrImport,
                physical_offset: publication.physical_start,
                len: publication.physical_end - publication.physical_start,
            })
            .collect();
        state.commit_snapshot(snapshot, events, Vec::new());
        state
    }

    pub(super) fn required_physical_end(&self) -> u32 {
        self.watched
            .last()
            .expect("canonical mutation state has no watched ranges")
            .physical_end
    }

    /// The physical ranges this state watches, as plain tuples.
    ///
    /// Exposed so the renderer/RSP mutation tracker can snapshot exactly what
    /// `commit_snapshot` will later compare against. Watching a different set
    /// there is what let an undeclared executable write slip through.
    /// The sealed baseline byte for one physical address, if watched.
    ///
    /// Diagnostic for the zero-baseline blocker: it answers whether `expected`
    /// ever received the published ROM bytes, which the digests cannot say.
    pub(super) fn expected_byte_at(&self, physical: u32) -> Option<u8> {
        self.watched.iter().find_map(|range| {
            (range.physical_start <= physical && physical < range.physical_end)
                .then(|| {
                    range
                        .expected
                        .get((physical - range.physical_start) as usize)
                        .copied()
                })
                .flatten()
        })
    }

    pub(super) fn watched_ranges(&self) -> Vec<(u32, u32)> {
        self.watched_ranges.to_vec()
    }

    pub(super) fn watched_ranges_slice(&self) -> &[(u32, u32)] {
        &self.watched_ranges
    }

    /// Snapshot the watched ranges straight from an RDRAM view.
    ///
    /// [`Self::read_snapshot`] takes a per-byte closure, which forces a
    /// bounds-checked call and a lane XOR for every byte. On WM2000 the
    /// watched region is the 1 MiB boot bank and this runs at every dispatch
    /// boundary, so that cost was measured at 21.6 ms per executor step --
    /// about 36 steps/second, dominating every run.
    ///
    /// `copy_logical_bytes` does the same work one native word at a time, so
    /// the check is amortized over four bytes. Callers that genuinely have
    /// only a byte reader keep using `read_snapshot`; the hot paths should
    /// use this.
    pub(super) fn read_snapshot_from_view(
        &self,
        view: &fn64_runtime::RdramView<'_>,
    ) -> Vec<Vec<u8>> {
        self.watched
            .iter()
            .map(|range| {
                let len = (range.physical_end - range.physical_start) as usize;
                // Recycle a retired baseline buffer rather than asking the
                // allocator for another megabyte.
                //
                // The snapshot is MOVED into `expected` by `commit_snapshot`
                // and `adopt_snapshot`, which hands the buffer it replaces to
                // `recycle`. Reusing those is what keeps a 1.14 MiB
                // allocate-and-free off this path: profiling attributed 6.2%
                // of self time to `_platform_memmove` and 2.7% to `madvise`,
                // which is the allocator faulting in and returning fresh
                // pages for a buffer the previous call had just released.
                //
                // `resize` after `clear` zero-fills, so a recycled buffer is
                // indistinguishable from `vec![0u8; len]` before the copy --
                // and `copy_logical_bytes` overwrites every byte regardless.
                let mut bytes = self.take_recycled_buffer();
                bytes.clear();
                bytes.resize(len, 0);
                view.copy_logical_bytes(
                    fn64_runtime::RdramAddr::from_offset(range.physical_start),
                    &mut bytes,
                );
                bytes
            })
            .collect()
    }

    /// A retired baseline buffer to refill, or a fresh one when the pool is empty.
    fn take_recycled_buffer(&self) -> Vec<u8> {
        self.recycled.borrow_mut().pop().unwrap_or_default()
    }

    /// Whether every watched byte still equals the sealed baseline.
    ///
    /// The same question `current_changed_ranges(&read_snapshot_from_view(v))
    /// .is_empty()` answers, decided without building the snapshot. On WM2000
    /// the watched region is the 1 MiB boot bank and "nothing changed" is the
    /// overwhelmingly common answer, so the snapshot the old form allocated,
    /// copied, and word-reversed was thrown away unread on nearly every
    /// dispatch. This settles it with one `memcmp` per range.
    ///
    /// A `false` answer may already have consumed the barrier's window: the
    /// barrier stays armed, and a second read reports only later writes plus
    /// promoted hot pages, possibly nothing. Callers fall back to the copying
    /// path, so every diagnostic and panic message is produced by the code that
    /// produced it before, and that path poisons the owner before it panics,
    /// which takes the barrier down so a caught panic cannot leave the next
    /// read trusting a drained window (#355).
    pub(super) fn matches_view(&self, view: &fn64_runtime::RdramView<'_>) -> bool {
        // TEMPORARY (mprotect feasibility census, 2026-08-07). One scan is one
        // boundary; closing the census here counts exactly the faults an
        // `mprotect` barrier would take in place of this scan.
        super::snapshots::mprotect_census::note_boundary();
        if !self.sealed {
            return false;
        }
        // The barrier answers the same question by reading only the watched
        // sub-ranges of pages the MMU reported written (or promoted hot), and
        // falls through to the full scan whenever it cannot -- `with_dirty_spans`
        // passes `None` for "scan". See
        // `WatchedExecutableBytesV1::matches_storage_within` for why the
        // restricted comparison decides the same predicate.
        use crate::write_barrier::{DirtyCheckOutcome, WriteTracker};
        crate::write_barrier::active_write_tracker().with_dirty_spans(|outcome| match outcome {
            DirtyCheckOutcome::DirtySpans(spans) => self
                .watched
                .iter()
                .all(|range| range.matches_storage_within(view, spans.as_tuples())),
            DirtyCheckOutcome::FullScanRequired => {
                self.watched.iter().all(|range| range.matches_storage(view))
            }
        })
    }

    /// Pure, barrier-free full-scan equality check for debug cross-checks.
    ///
    /// Unlike [`Self::matches_view`], this never reads or consumes the write
    /// barrier or advances hot-page promotion counters, so debug assertions
    /// never perturb the barrier lifecycle relative to release builds.
    #[cfg(debug_assertions)]
    pub(super) fn full_scan_matches_view(&self, view: &fn64_runtime::RdramView<'_>) -> bool {
        self.sealed && self.watched.iter().all(|range| range.matches_storage(view))
    }

    /// Pure, barrier-free full-scan changed-range check for debug cross-checks.
    ///
    /// Unlike [`Self::changed_ranges_from_view`], this never consumes the
    /// barrier's current recording window, so it stays valid even immediately
    /// after an earlier `changed_ranges_from_view` already drained the window.
    #[cfg(debug_assertions)]
    pub(super) fn full_scan_changed_ranges(
        &self,
        view: &fn64_runtime::RdramView<'_>,
    ) -> Option<Vec<(u32, u32)>> {
        if !self.sealed {
            return None;
        }
        let mut changed = Vec::new();
        for range in &self.watched {
            if !range.changed_ranges_into(view, &mut changed) {
                return None;
            }
        }
        Some(changed)
    }

    /// The changed ranges within an explicit ascending, disjoint span list
    /// `spans`, without consulting or consuming the write barrier.
    ///
    /// Used ONLY when the caller has just proven every watched byte equals the
    /// sealed baseline and then wrote exclusively inside `spans` with zero
    /// intervening guest/host code. Returns `None` when unsealed or unmapped.
    pub(super) fn changed_ranges_in_spans(
        &self,
        view: &fn64_runtime::RdramView<'_>,
        spans: &[(u32, u32)],
    ) -> Option<Vec<(u32, u32)>> {
        if !self.sealed {
            return None;
        }
        let mut changed = Vec::new();
        for range in &self.watched {
            if !range.changed_ranges_within(view, spans, &mut changed) {
                return None;
            }
        }
        Some(changed)
    }

    /// The changed ranges, decided against live storage without a snapshot.
    ///
    /// Exactly what `current_changed_ranges(&read_snapshot_from_view(v))`
    /// returns -- same ranges, same order -- and the equivalence is asserted
    /// over randomized contents and change patterns by
    /// `changed_ranges_from_view_matches_the_copying_path`.
    ///
    /// `matches_view` already decides the boolean form of this in one `memcmp`
    /// per range, and this is the same comparison carried far enough to name
    /// the bytes. That is what lets the commit path stop materializing 1.44 MiB
    /// per commit: the snapshot's only consumers were this comparison and the
    /// baseline update, and the update only needs the bytes that changed.
    ///
    /// `None` means some watched byte is outside storage. The caller must then
    /// fall back to the copying path, which raises the panic that owes.
    pub(super) fn changed_ranges_from_view(
        &self,
        view: &fn64_runtime::RdramView<'_>,
    ) -> Option<Vec<(u32, u32)>> {
        // Before sealing there is no baseline: `expected` is empty, so a
        // comparison against it means nothing. `matches_view` refuses the same
        // way, and callers fall back to the copying path.
        if !self.sealed {
            return None;
        }
        // As `matches_view`: read only the barrier's watched sub-ranges when it
        // can answer, and the whole region when it cannot.
        // `changed_ranges_within` names the same bytes over those spans that
        // the full scan names over the region, which
        // `barrier_restricted_changed_ranges_match_the_full_scan` asserts over
        // randomized contents.
        use crate::write_barrier::{DirtyCheckOutcome, WriteTracker};
        crate::write_barrier::active_write_tracker().with_dirty_spans(|outcome| {
            let mut changed = Vec::new();
            match outcome {
                DirtyCheckOutcome::DirtySpans(spans) => {
                    for (range, touching) in self.dirty_candidates(spans) {
                        if !range.changed_ranges_within(view, touching, &mut changed) {
                            return None;
                        }
                    }
                }
                DirtyCheckOutcome::FullScanRequired => {
                    for range in &self.watched {
                        if !range.changed_ranges_into(view, &mut changed) {
                            return None;
                        }
                    }
                }
            }
            Some(changed)
        })
    }

    /// The watched ranges that a span touches, each once, in ascending order and
    /// with the spans that touch it.
    ///
    /// Both lists are ascending and disjoint, so this walks them side by side.
    /// Dirty pages can lie far apart with many ranges between them, so the step
    /// to the next range doubles until it is far enough.
    pub(super) fn dirty_candidates<'a>(
        &'a self,
        spans: crate::write_barrier::DirtySpanSet<'a>,
    ) -> impl Iterator<Item = (&'a WatchedExecutableBytesV1, &'a [(u32, u32)])> {
        // The bounds of `watched` side by side, without the bytes between them.
        let ranges = &*self.watched_ranges;
        let mut spans = spans.as_tuples();
        let mut next = 0;
        std::iter::from_fn(move || {
            loop {
                let &(start, _) = spans.first()?;
                next += count_ending_by(&ranges[next..], start);
                let &(low, high) = ranges.get(next)?;
                // Spans in the gap before this range touch none.
                let gap = spans.iter().take_while(|span| span.1 <= low).count();
                spans = &spans[gap..];
                let touching = spans.iter().take_while(|span| span.0 < high).count();
                let Some(last) = touching.checked_sub(1) else {
                    continue;
                };
                let found = (&self.watched[next], &spans[..touching]);
                next += 1;
                // Only the last of them can reach the next range as well.
                spans = &spans[last + usize::from(spans[last].1 <= high)..];
                return Some(found);
            }
        })
    }

    pub(super) fn read_snapshot(
        &self,
        mut read_physical_byte: impl FnMut(u32) -> u8,
    ) -> Vec<Vec<u8>> {
        self.watched
            .iter()
            .map(|range| {
                (range.physical_start..range.physical_end)
                    .map(&mut read_physical_byte)
                    .collect()
            })
            .collect()
    }

    /// The v3 Merkle-root digest of an ARBITRARY snapshot, from scratch.
    ///
    /// A pure function of the watched range bounds and the bytes handed in --
    /// it reads no cache and depends on no history. Callers pass snapshots that
    /// are not the current baseline (validation hashes an all-zero snapshot to
    /// reconstruct the sealed-from-zero `before_sha256`), so this must stay
    /// cache-free to remain correct for them.
    ///
    /// This is the DEFINITION of the digest: leaves in page order, levels
    /// collapsed pairwise, the apex bound to the range geometry, and the range
    /// roots bound in watched order. [`Self::digest_expected`] is the
    /// incremental form, valid only for the state's own baseline; the
    /// determinism test asserts the two agree after every commit.
    pub(super) fn digest_snapshot(&self, snapshot: &[Vec<u8>]) -> [u8; 32] {
        let range_roots = self
            .watched
            .iter()
            .zip(snapshot)
            .map(|(range, bytes)| {
                let count = bytes.len().div_ceil(CANONICAL_WATCHED_BYTES_PAGE_BYTES_V2);
                let mut tree = WatchedPageTreeV3::default();
                {
                    let leaves = tree.leaves_mut();
                    leaves.reserve(count);
                    for index in 0..count {
                        let lo = index * CANONICAL_WATCHED_BYTES_PAGE_BYTES_V2;
                        let hi = (lo + CANONICAL_WATCHED_BYTES_PAGE_BYTES_V2).min(bytes.len());
                        leaves.push(watched_page_digest_v3(
                            range.physical_start,
                            range.physical_end,
                            index as u32,
                            &bytes[lo..hi],
                        ));
                    }
                }
                tree.rebuild_upper_levels(range.physical_start, range.physical_end);
                watched_range_root_digest_v3(
                    range.physical_start,
                    range.physical_end,
                    count as u64,
                    tree.apex(),
                )
            })
            .collect::<Vec<_>>();
        watched_root_digest_v3(range_roots.iter())
    }

    /// The v3 root over the CURRENT baseline, from the maintained tree.
    ///
    /// This is the incremental form and the reason the v3 migration exists. v2
    /// made the leaves incremental but left the root flat: it absorbed 32 bytes
    /// per PAGE on every commit -- 11,872 bytes on WM2000 -- so a four-byte
    /// guest store still paid for the whole region's worth of page digests.
    /// v3 reads only one 32-byte apex per RANGE, because
    /// `refresh_page_digests_over` has already walked the changed leaf's
    /// ancestors: 9 node hashes for WM2000's 370-page range.
    ///
    /// Equal to `digest_snapshot(&expected)` by construction -- the tree is
    /// maintained to be precisely what rebuilding it over `expected` yields,
    /// and both roots are the same pure function of the apexes and the range
    /// bounds. Asserted in
    /// `page_tree_root_is_independent_of_incremental_history`.
    pub(super) fn digest_expected(&self) -> [u8; 32] {
        let range_roots = self
            .watched
            .iter()
            .map(|range| range.range_root_v3())
            .collect::<Vec<_>>();
        watched_root_digest_v3(range_roots.iter())
    }

    pub(super) fn seal_with(&mut self, read_physical_byte: impl FnMut(u32) -> u8) {
        if self.sealed {
            return;
        }
        let snapshot = self.read_snapshot(read_physical_byte);
        let mut recycled = self.recycled.borrow_mut();
        let watched_len = self.watched.len();
        for (range, bytes) in self.watched.iter_mut().zip(snapshot) {
            let retired = range.set_expected(bytes);
            if recycled.len() < watched_len {
                recycled.push(retired);
            }
        }
        drop(recycled);
        let expected_sha256 = self.digest_expected();
        self.journal_root_sha256 = canonical_mutation_initial_root(
            expected_sha256,
            self.watched
                .iter()
                .map(|range| PendingExecutableWriteEvidenceSnapshot {
                    physical_start: range.physical_start,
                    physical_end: range.physical_end,
                }),
        );
        self.expected_sha256 = Some(expected_sha256);
        self.sealed = true;
    }

    pub(super) fn current_changed_ranges(&self, snapshot: &[Vec<u8>]) -> Vec<(u32, u32)> {
        let mut changed = Vec::new();
        for (range, current) in self.watched.iter().zip(snapshot) {
            assert_eq!(range.expected.len(), current.len());
            let expected = range.expected.as_slice();
            // Byte-at-a-time over the 1 MiB boot bank, at every dispatch
            // boundary, with "nothing changed" as the overwhelmingly common
            // answer. `==` on slices lowers to memcmp, so settle that case in
            // one shot and only walk bytes once something actually differs.
            if expected == current.as_slice() {
                continue;
            }
            let mut index = 0;
            while index < current.len() {
                // Skip equal bytes a chunk at a time. Chunk boundaries do not
                // affect the result: the byte loop below still finds the exact
                // first and last differing byte, so the emitted ranges are
                // identical to the scalar scan's.
                const CHUNK: usize = 16;
                while index + CHUNK <= current.len()
                    && expected[index..index + CHUNK] == current[index..index + CHUNK]
                {
                    index += CHUNK;
                }
                if index >= current.len() {
                    break;
                }
                if expected[index] == current[index] {
                    index += 1;
                    continue;
                }
                let start = index;
                index += 1;
                while index < current.len() && expected[index] != current[index] {
                    index += 1;
                }
                changed.push((
                    range.physical_start + start as u32,
                    range.physical_start + index as u32,
                ));
            }
        }
        changed
    }

    pub(super) fn clipped_declarations(
        &self,
        events: &[GuestWriteEvent],
    ) -> Vec<AttributedExecutableWriteEvidenceV1> {
        let mut declarations = Vec::new();
        for &event in events {
            let (physical_start, byte_len) = event.range();
            let physical_end = physical_start.checked_add(byte_len).unwrap_or_else(|| {
                recompiled_gap_panic(format!(
                    "attributed executable write overflows: {physical_start:#010x} + {byte_len:#x}"
                ))
            });
            for watched in &self.watched {
                let start = physical_start.max(watched.physical_start);
                let end = physical_end.min(watched.physical_end);
                if start < end {
                    declarations.push(AttributedExecutableWriteEvidenceV1 {
                        channel: event.channel(),
                        physical_start: start,
                        physical_end: end,
                    });
                }
            }
        }
        declarations
    }

    fn first_uncovered_changed_range(
        declarations: &[AttributedExecutableWriteEvidenceV1],
        changed: &[(u32, u32)],
    ) -> Option<(u32, u32)> {
        if declarations.len() == 1 {
            let decl = &declarations[0];
            for &(changed_start, changed_end) in changed {
                if decl.physical_start > changed_start {
                    return Some((changed_start, changed_end));
                }
                if decl.physical_end < changed_end {
                    let uncovered_start = decl.physical_end.max(changed_start);
                    return Some((uncovered_start, changed_end));
                }
            }
            return None;
        }
        let mut intervals = declarations
            .iter()
            .map(|declaration| (declaration.physical_start, declaration.physical_end))
            .collect::<Vec<_>>();
        intervals.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
        for (start, end) in intervals {
            if let Some((_, previous_end)) = merged.last_mut() {
                if start <= *previous_end {
                    *previous_end = (*previous_end).max(end);
                    continue;
                }
            }
            merged.push((start, end));
        }

        let mut interval_index = 0;
        for &(changed_start, changed_end) in changed {
            while interval_index < merged.len() && merged[interval_index].1 <= changed_start {
                interval_index += 1;
            }
            let mut cursor = changed_start;
            let mut candidate = interval_index;
            while candidate < merged.len() && merged[candidate].0 <= cursor {
                cursor = cursor.max(merged[candidate].1);
                if cursor >= changed_end {
                    break;
                }
                candidate += 1;
            }
            if cursor < changed_end {
                return Some((cursor, changed_end));
            }
        }
        None
    }

    /// Run the dispatch reconcile without building a snapshot, if bytes match.
    ///
    /// Returns whether it fully discharged the reconcile. The guards are the
    /// same three [`Self::reconcile_snapshot_before_dispatch`] runs, in the
    /// same order, and they run unconditionally here -- only the comparison is
    /// avoided, and only when [`Self::matches_view`] has already proved it
    /// would find nothing. `false` means "not decided", and the caller then
    /// runs the copying path unchanged, so any change is reported by exactly
    /// the original code with its original diagnostics.
    pub(super) fn reconcile_matched_before_dispatch(
        &self,
        view: &fn64_runtime::RdramView<'_>,
    ) -> bool {
        self.assert_not_poisoned();
        assert!(
            self.sealed,
            "canonical executable mutation state is not sealed"
        );
        let pending = PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|writes| writes.borrow().len());
        assert_eq!(
            pending, 0,
            "canonical executable dispatch attempted with {pending} attributed write(s) not yet invalidated"
        );
        self.matches_view(view)
    }

    pub(super) fn reconcile_snapshot_before_dispatch(&mut self, snapshot: Vec<Vec<u8>>) {
        self.assert_not_poisoned();
        assert!(
            self.sealed,
            "canonical executable mutation state is not sealed"
        );
        let pending = PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|writes| writes.borrow().len());
        assert_eq!(
            pending, 0,
            "canonical executable dispatch attempted with {pending} attributed write(s) not yet invalidated"
        );
        if let Some((physical_start, physical_end)) =
            self.current_changed_ranges(&snapshot).into_iter().next()
        {
            // Report what the journal knows about this byte. The panic site in
            // `execution.rs` cannot: `mutation_evidence_snapshot()` returns
            // None there, so its dump prints nothing. Here the state is in
            // hand, and the question is precisely whether some earlier entry
            // DID declare this address -- which separates "no writer
            // attributed it" from "a writer attributed it and the baseline was
            // not advanced", the two causes that produce this same message.
            // The actual VALUES. Every writer-side hypothesis is eliminated, so
            // what matters now is whether `expected` was ever correct for this
            // byte -- which the digests cannot say and no run has captured.
            let (expected_byte, live_byte) = self
                .watched
                .iter()
                .zip(&snapshot)
                .find_map(|(range, bytes)| {
                    (range.physical_start <= physical_start && physical_start < range.physical_end)
                        .then(|| {
                            let index = (physical_start - range.physical_start) as usize;
                            (
                                range.expected.get(index).copied(),
                                bytes.get(index).copied(),
                            )
                        })
                })
                .unwrap_or((None, None));
            // A RANGE around the byte, so the shape of the discrepancy is
            // visible: a contiguous zero run means seal preceded publication
            // for that region, while scattered differences mean the
            // publication wrote something other than the ROM slice.
            let window = self
                .watched
                .iter()
                .zip(&snapshot)
                .find_map(|(range, bytes)| {
                    (range.physical_start <= physical_start && physical_start < range.physical_end)
                        .then(|| {
                            let index = (physical_start - range.physical_start) as usize;
                            let lo = index.saturating_sub(8);
                            let hi = (index + 8).min(bytes.len());
                            let expected: Vec<String> = range.expected[lo..hi]
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect();
                            let live: Vec<String> = bytes[lo..hi]
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect();
                            format!(
                                "at {:#010x} expected[{}] live[{}]",
                                range.physical_start + lo as u32,
                                expected.join(" "),
                                live.join(" "),
                            )
                        })
                })
                .unwrap_or_default();
            let declarations = self
                .entries
                .iter()
                .flat_map(|entry| {
                    entry.declared_writes.iter().map(move |write| {
                        (
                            entry.sequence,
                            write.channel,
                            write.physical_start,
                            write.physical_end,
                        )
                    })
                })
                .filter(|(_, _, start, end)| *start <= physical_start && physical_end <= *end)
                .map(|(sequence, channel, start, end)| {
                    format!("seq={sequence} {channel:?} [{start:#010x},{end:#010x})")
                })
                .collect::<Vec<_>>();
            let message = format!(
                "unjournaled executable mutation changed physical RDRAM [{physical_start:#010x}, {physical_end:#010x}) before canonical static dispatch; \
                 expected={expected_byte:?} live={live_byte:?} window={window} \
                 journal_entries={} covering_declarations={} [{}]",
                self.entries.len(),
                declarations.len(),
                declarations.join("; "),
            );
            // The comparison that found this already drained the barrier, and
            // `expected` was not advanced: only poisoning (which disarms) stops
            // a caught panic from letting the next reconcile pass (#355).
            self.poison(message.clone());
            recompiled_gap_panic(message);
        }
    }

    /// Accept the current bytes as the baseline without journalling a batch.
    ///
    /// Used when a second commit path finds the queue already drained: there is
    /// nothing to attribute, but leaving `expected` stale makes the next
    /// dispatch re-detect a change that was already accounted for.
    pub(super) fn adopt_snapshot(&mut self, snapshot: Vec<Vec<u8>>) {
        self.assert_not_poisoned();
        if !self.sealed {
            return;
        }
        // The overwhelmingly common case is that nothing changed: this path runs
        // on every dispatch whose declaration queue was already drained. Equal
        // bytes have an equal digest by definition, so re-hashing every watched
        // byte to re-derive a value we already hold is pure cost -- and it was
        // ~30% of the shell's entire profile before this check.
        if self
            .watched
            .iter()
            .map(|range| &range.expected)
            .eq(snapshot.iter())
        {
            return;
        }
        let mut recycled = self.recycled.borrow_mut();
        let watched_len = self.watched.len();
        for (range, bytes) in self.watched.iter_mut().zip(snapshot) {
            let retired = range.set_expected(bytes);
            if recycled.len() < watched_len {
                recycled.push(retired);
            }
        }
        drop(recycled);
        // AFTER `set_expected`: the incremental root reads the page digests it
        // just refreshed. This is the whole win -- 32 bytes per page instead of
        // every watched byte.
        self.expected_sha256 = Some(self.digest_expected());
    }

    /// Accept live RDRAM as the baseline without materializing a snapshot.
    ///
    /// The snapshot-free twin of [`Self::adopt_snapshot`]. `changed` comes from
    /// [`Self::changed_ranges_from_view`], so an empty list means the live
    /// bytes already equal the baseline -- the same early return
    /// `adopt_snapshot` makes when `expected` equals the snapshot, reached
    /// without the comparison having copied anything.
    pub(super) fn adopt_from_view(
        &mut self,
        view: &fn64_runtime::RdramView<'_>,
        changed: Vec<(u32, u32)>,
    ) {
        self.assert_not_poisoned();
        if !self.sealed || changed.is_empty() {
            return;
        }
        let record_evidence =
            !self.evidence_omitted && EXECUTABLE_MUTATION_JOURNAL_EVIDENCE_ENABLED.with(Cell::get);
        self.pending_changed = changed;
        self.adopt_changed_from_view(view, record_evidence);
        self.pending_changed.clear();
        if record_evidence {
            // AFTER the baseline update: the incremental root reads the page
            // digests `apply_changed_from_view` just refreshed.
            self.expected_sha256 = Some(self.digest_expected());
        } else {
            self.evidence_omitted = true;
        }
    }

    pub(super) fn commit_snapshot(
        &mut self,
        snapshot: Vec<Vec<u8>>,
        events: Vec<GuestWriteEvent>,
        invalidated_generations: Vec<GenerationId>,
    ) {
        self.assert_not_poisoned();
        assert!(
            self.sealed,
            "canonical executable mutation state is not sealed"
        );
        let changed = self.current_changed_ranges(&snapshot);
        self.commit_changed(
            changed,
            events,
            invalidated_generations,
            |state, record_evidence| {
                let mut recycled = state.recycled.borrow_mut();
                let watched_len = state.watched.len();
                for (range, bytes) in state.watched.iter_mut().zip(snapshot) {
                    let retired = range.set_expected_with_digests(bytes, record_evidence);
                    if recycled.len() < watched_len {
                        recycled.push(retired);
                    }
                }
            },
        );
    }

    /// Commit a change set whose bytes are already in live RDRAM.
    ///
    /// The snapshot-free twin of [`Self::commit_snapshot`]: the changed ranges
    /// come from [`Self::changed_ranges_from_view`] rather than from a
    /// materialized copy, and the baseline is refreshed over just those ranges
    /// instead of being wholesale replaced. Everything downstream -- the
    /// attribution guard, the journal entry, the digests -- is the same code
    /// reached through [`Self::commit_changed`].
    ///
    /// The `expected` baseline lands byte-identical to what the copying path
    /// would have produced: bytes inside the changed ranges are re-read through
    /// the same `copy_logical_bytes` lane mapping, and bytes outside them were
    /// proven equal to the baseline by the comparison that produced `changed`.
    pub(super) fn commit_from_view(
        &mut self,
        view: &fn64_runtime::RdramView<'_>,
        changed: Vec<(u32, u32)>,
        events: Vec<GuestWriteEvent>,
        invalidated_generations: Vec<GenerationId>,
    ) {
        self.assert_not_poisoned();
        assert!(
            self.sealed,
            "canonical executable mutation state is not sealed"
        );
        self.commit_changed(changed, events, invalidated_generations, |state, record_evidence| {
            state.adopt_changed_from_view(view, record_evidence);
        });
    }

    /// Refresh the baseline over `self.pending_changed`, per watched range.
    ///
    /// Split out so both commit forms hand `commit_changed` a closure of the
    /// same shape. The changed list is partitioned by watched range here rather
    /// than carried per range, because the journal entry needs it flat.
    fn adopt_changed_from_view(
        &mut self,
        view: &fn64_runtime::RdramView<'_>,
        refresh_digests: bool,
    ) {
        let changed = std::mem::take(&mut self.pending_changed);
        let mut cursor = 0;
        for range in &mut self.watched {
            let first = cursor;
            while cursor < changed.len() && changed[cursor].0 < range.physical_end {
                cursor += 1;
            }
            range.apply_changed_from_view(view, &changed[first..cursor], refresh_digests);
        }
        debug_assert_eq!(cursor, changed.len());
        self.pending_changed = changed;
    }

    fn commit_changed(
        &mut self,
        changed: Vec<(u32, u32)>,
        events: Vec<GuestWriteEvent>,
        mut invalidated_generations: Vec<GenerationId>,
        adopt: impl FnOnce(&mut Self, bool),
    ) {
        let declarations = self.clipped_declarations(&events);
        if let Some((physical_start, physical_end)) =
            Self::first_uncovered_changed_range(&declarations, &changed)
        {
            // Name the writers that DID declare, and every range that changed.
            //
            // Without this the message says only that some byte was
            // undeclared, which is the one fact that does not narrow anything:
            // the whole question is which writer under-declared, and answering
            // it previously meant re-instrumenting and re-running a
            // multi-hour route. The channels and ranges are already in hand
            // here, so carrying them costs nothing on the failure path and
            // makes each occurrence self-explaining.
            let declared = declarations
                .iter()
                .map(|declaration| {
                    format!(
                        "{:?}[{:#010x},{:#010x})",
                        declaration.channel, declaration.physical_start, declaration.physical_end
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            let changed_ranges = changed
                .iter()
                .map(|(start, end)| format!("[{start:#010x},{end:#010x})"))
                .collect::<Vec<_>>()
                .join(" ");
            let message = format!(
                "executable mutation changed physical RDRAM [{physical_start:#010x}, {physical_end:#010x}) \
                 outside every attributed writer declaration; \
                 declared={{{declared}}} changed={{{changed_ranges}}} \
                 events={} declarations={}",
                events.len(),
                declarations.len()
            );
            // As in `reconcile_snapshot_before_dispatch`: `changed` may have
            // come from a consuming barrier read, and `adopt` will not run
            // (#355).
            self.poison(message.clone());
            recompiled_gap_panic(message);
        }
        if declarations.is_empty() && changed.is_empty() {
            return;
        }

        let before_sha256 = self
            .expected_sha256
            .expect("sealed mutation state has no expected digest");
        // With no changed range, the snapshot equals `expected` byte for byte,
        // so its digest IS `before_sha256` -- hashing 1 MiB to rediscover a
        // value already in hand is pure cost. This case is common: a writer
        // declares a store that writes back the same bytes, so the declaration
        // list is non-empty while nothing actually differs.
        //
        // Not an approximation. `changed` comes from `current_changed_ranges`,
        // which compares the snapshot against `expected` byte for byte, so
        // empty means equal and equal bytes have an equal digest.
        //
        // The baseline is adopted BEFORE the digest is read, so the entry can
        // be built from the incremental root. Moving the adoption earlier is
        // safe here: every check that inspects the old baseline -- the
        // `current_changed_ranges` comparison and the
        // `first_uncovered_changed_range` guard -- has already run and
        // panicked if it was going to, and `changed` is already materialized.
        let record_evidence =
            !self.evidence_omitted && EXECUTABLE_MUTATION_JOURNAL_EVIDENCE_ENABLED.with(Cell::get);
        self.pending_changed = changed;
        adopt(self, record_evidence);
        let changed = std::mem::take(&mut self.pending_changed);
        let sequence = self.next_sequence;
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .expect("canonical executable mutation sequence overflow");
        if !record_evidence {
            self.evidence_omitted = true;
            return;
        }
        let after_sha256 = if changed.is_empty() {
            before_sha256
        } else {
            self.digest_expected()
        };
        invalidated_generations.sort_unstable();
        invalidated_generations.dedup();
        let mut entry = ExecutableMutationBatchEvidenceV1 {
            sequence,
            declared_writes: declarations,
            changed_ranges: changed
                .into_iter()
                .map(
                    |(physical_start, physical_end)| PendingExecutableWriteEvidenceSnapshot {
                        physical_start,
                        physical_end,
                    },
                )
                .collect(),
            before_sha256,
            after_sha256,
            invalidated_generations,
            journal_root_sha256: [0; 32],
        };
        entry.journal_root_sha256 = canonical_mutation_entry_root(self.journal_root_sha256, &entry);
        let journal_root_sha256 = entry.journal_root_sha256;
        self.entries.push(entry);
        self.expected_sha256 = Some(after_sha256);
        self.journal_root_sha256 = journal_root_sha256;
    }

    pub(super) fn evidence_snapshot(&self) -> CanonicalExecutableMutationJournalEvidenceV1 {
        let open_host_transactions = self
            .host_transactions
            .values()
            .flat_map(|stack| stack.iter().copied())
            .collect();
        CanonicalExecutableMutationJournalEvidenceV1 {
            schema: CANONICAL_EXECUTABLE_MUTATION_JOURNAL_SCHEMA_V1.to_string(),
            watched_ranges: self
                .watched
                .iter()
                .map(|range| PendingExecutableWriteEvidenceSnapshot {
                    physical_start: range.physical_start,
                    physical_end: range.physical_end,
                })
                .collect(),
            sealed: self.sealed,
            expected_sha256: self.expected_sha256,
            entries: self.entries.clone(),
            journal_root_sha256: self.journal_root_sha256,
            pending_attributed_writes: PENDING_ATTRIBUTED_EXECUTABLE_WRITES
                .with(|writes| writes.borrow().len()),
            open_host_transactions,
        }
    }
}

/// The inner AOT dispatch consumes `ResolveCall` itself, so a call to a
/// routine whose host binding was recognized after install would run its
/// guest copy. This asks the same question the dynamic lane does
/// (`resolve_unified_catalog_call`): revalidate the binding that owns the
/// target, then whether it reaches a host function now. With no recognizer
/// installed the answer is `Unbound` without touching the target.
///
/// A scan this call triggers can move the running-thread global. Guest code
/// must not run before the unified loop publishes the handle there
/// (DESIGN.md, dynamic host bindings), so that case hands the call back.
#[cfg(feature = "dynamic-mapped-runtime")]
impl fn64_cpu_runtime::LateHostBindings for CanonicalLiveBlockProgramV1 {
    fn late_call(
        &self,
        target_pc: GuestPc,
        ctx: &RsContext,
        mem: &Rdram<'_>,
    ) -> fn64_cpu_runtime::LateCall {
        use fn64_cpu_runtime::LateCall;
        if !self.dynamic_host_bindings_installed() {
            return LateCall::Unbound;
        }
        self.refresh_dynamic_host_bindings_at(target_pc, ctx, mem);
        if self.running_thread_publish_pending() {
            return LateCall::Revalidate;
        }
        if self
            .resolve_active_host_beyond_catalog(target_pc.get(), ctx)
            .is_some()
        {
            LateCall::Host
        } else {
            LateCall::Unbound
        }
    }

    fn local_transfers_settled(&self, range: std::ops::Range<u32>) -> bool {
        if self.local_bindings_quiet() || self.kseg0_range_ready_for_per_target(range.clone()) {
            return true;
        }
        // Native overlay and gap entries can stand in for a dynamic block.
        self.install
            .overlays
            .as_ref()
            .is_none_or(|o| o.only_resident(range))
    }

    fn local_dynamic_blocked_pcs(
        &self,
        range: std::ops::Range<u32>,
    ) -> Option<Option<std::sync::Arc<[u32]>>> {
        if self.running_thread_publish_pending() {
            return None;
        }
        if !self.dynamic_host_bindings_installed() {
            return Some(None);
        }
        self.dynamic_host_blocked_kseg0_pcs_for_range(range)
    }

    fn local_target_check(
        &self,
        range: std::ops::Range<u32>,
    ) -> Option<fn64_cpu_runtime::LocalTargetCheck> {
        if self.local_bindings_quiet() {
            return None;
        }
        let calls_only = self
            .install
            .overlays
            .as_ref()
            .is_none_or(|o| o.only_resident(range.clone()));
        self.kseg0_range_ready_for_per_target(range).then_some(
            fn64_cpu_runtime::LocalTargetCheck {
                line_clean: super::dynamic_bindings::kseg0_line_is_clean,
                span_clean: super::dynamic_bindings::kseg0_span_is_clean,
                calls_only,
            },
        )
    }

    fn entry_unsettled(&self, target_pc: GuestPc, ctx: &RsContext, mem: &Rdram<'_>) -> bool {
        self.stands_in_for_a_dynamic_block(target_pc)
            && !self.dynamic_host_bindings_settled_at(target_pc, ctx, mem)
    }
}

#[cfg(not(feature = "dynamic-mapped-runtime"))]
impl fn64_cpu_runtime::LateHostBindings for CanonicalLiveBlockProgramV1 {
    fn local_dynamic_blocked_pcs(
        &self,
        _: std::ops::Range<u32>,
    ) -> Option<Option<std::sync::Arc<[u32]>>> {
        Some(None)
    }

    fn late_call(
        &self,
        _: GuestPc,
        _: &RsContext,
        _: &Rdram<'_>,
    ) -> fn64_cpu_runtime::LateCall {
        fn64_cpu_runtime::LateCall::Unbound
    }
}

#[cfg(test)]
thread_local! {
    /// Runs an install through the other dispatcher, to compare the two.
    pub(super) static FORCE_NATIVE_IMAGE_DISPATCH: Cell<Option<bool>> = const { Cell::new(None) };
}

impl CanonicalLiveBlockProgramV1 {
    pub(super) fn charge_canonical_instructions(&self, instructions: u32) {
        assert!(
            instructions > 0,
            "canonical instruction charge must be nonzero"
        );
        let charged = self
            .canonical_charged_instructions
            .get()
            .checked_add(u64::from(instructions))
            .expect("canonical BlockProgram instruction count overflow");
        if let Some(limit) = self.canonical_instruction_limit.get() {
            assert!(
                charged <= limit,
                "canonical BlockProgram exceeded exact instruction limit {limit}: charged {charged}"
            );
        }
        self.canonical_charged_instructions.set(charged);
    }

    pub(super) fn next_dispatch_budget(&self) -> InstructionBudget {
        let configured = self.install.budget();
        let Some(limit) = self.canonical_instruction_limit.get() else {
            return configured;
        };
        let charged = self.canonical_charged_instructions.get();
        let remaining = limit.checked_sub(charged).unwrap_or_else(|| {
            recompiled_gap_panic(format!(
                "canonical instruction limit {limit} is behind charged work {charged}"
            ))
        });
        if remaining == 0 {
            recompiled_gap_panic(format!(
                "canonical exact checkpoint limit {limit} was already reached"
            ));
        }
        let remaining = u32::try_from(remaining).unwrap_or(u32::MAX);
        InstructionBudget::new(configured.get().min(remaining))
            .expect("canonical exact checkpoint budget was checked against the minimum")
    }

    pub(super) fn publish_checkpoint(
        &self,
        instructions: u32,
        exit: BlockExit,
        prepared_continuation: Option<CanonicalPreparedContinuationV1>,
        ctx: &RsContext,
    ) {
        let thread = crate::current_thread_id("canonical checkpoint publication");
        self.thread_publications.borrow_mut().insert(
            thread,
            CanonicalThreadPublicationV1::Exact(CanonicalThreadCheckpointEvidenceV1 {
                thread,
                cpu: ctx.evidence_snapshot_v1(),
                charged_instructions: instructions,
                canonical_charged_instructions_at_publication: self
                    .canonical_charged_instructions
                    .get(),
                pending_exit: exit,
                prepared_continuation,
            }),
        );
    }

    pub(super) fn publish_opaque_host(&self, target: GuestPc, resume: ExecutionKey) {
        let thread = crate::current_thread_id("canonical host publication");
        self.thread_publications.borrow_mut().insert(
            thread,
            CanonicalThreadPublicationV1::OpaqueHostInFlight {
                thread,
                target,
                resume,
            },
        );
    }

    pub(super) fn publish_parked_fault(&self, fault: CpuFault, ctx: &RsContext) {
        let thread = crate::current_thread_id("canonical parked-fault publication");
        self.thread_publications.borrow_mut().insert(
            thread,
            CanonicalThreadPublicationV1::ParkedFaultOpaque {
                thread,
                post_exception_cpu: ctx.evidence_snapshot_v1(),
                fault,
                canonical_charged_instructions_at_publication: self
                    .canonical_charged_instructions
                    .get(),
            },
        );
    }

    pub(super) fn publish_returned(&self, ctx: &RsContext) {
        let thread = crate::current_thread_id("canonical return publication");
        self.thread_publications.borrow_mut().insert(
            thread,
            CanonicalThreadPublicationV1::Returned {
                thread,
                cpu: ctx.evidence_snapshot_v1(),
            },
        );
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn enable_dynamic_mapped_execution(&self) {
        let mut dynamic = self.dynamic_units.borrow_mut();
        assert!(
            dynamic.is_none(),
            "dynamic mapped execution is already installed"
        );
        *dynamic = Some(fn64_cpu_runtime::DynamicMappedUnitCatalogV1::new_linked());
        if let (Some(_), Some(generations)) = (&self.install.overlays, &self.generations) {
            let gen_ref = generations.borrow();
            NATIVE_IMAGE_RANGES.with(|ranges| {
                let mut ranges = ranges.borrow_mut();
                ranges.clear();
                ranges.extend(
                    gen_ref
                        .physical_invalidation_ranges()
                        .into_iter()
                        .map(|range| (range.physical_start(), range.physical_end())),
                );
            });
            sync_active_native_image_ranges(&gen_ref);
        }
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn enable_dynamic_mapped_execution_with_exact_static_key_withheld(
        &self,
        selected: ExecutionKey,
    ) {
        assert_eq!(
            selected,
            self.install.entry(),
            "operational exact-key withholding must select the canonical catalog entry {} rather than {selected}",
            self.install.entry()
        );
        let resolved = self.resolve_transfer(selected.bank, selected.pc).unwrap_or_else(|fault| {
            recompiled_gap_panic(format!(
                "operational exact-key withholding selected {selected}, which is absent from the installed static catalog: {fault}"
            ))
        });
        assert_eq!(
            resolved, selected,
            "operational exact-key withholding selected {selected}, but the installed static catalog resolves that address as {resolved}"
        );
        self.enable_dynamic_mapped_execution();
        self.dynamic_withheld_static_key.set(Some(selected));
    }

    pub(super) fn dynamic_execution_installed(&self) -> bool {
        #[cfg(feature = "dynamic-mapped-runtime")]
        {
            self.dynamic_units.borrow().is_some()
        }
        #[cfg(not(feature = "dynamic-mapped-runtime"))]
        {
            false
        }
    }

    #[cfg(all(test, feature = "dynamic-mapped-runtime"))]
    pub(super) fn record_dynamic_execution_fast(
        &self,
        attempted_entry: ExecutionKey,
        run: &fn64_cpu_runtime::DynamicMappedFastRunV1,
    ) {
        self.record_dynamic_unit_execution(
            run.unit_id as usize,
            attempted_entry,
            run.identity,
            run.entry,
            run.instruction_slice().iter().copied(),
            run.run,
            std::num::NonZeroU32::MIN,
        );
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn record_dynamic_block_execution_fast(
        &self,
        attempted_entry: ExecutionKey,
        run: &fn64_cpu_runtime::DynamicMappedBlockViewV1<'_>,
    ) {
        let Some(unit_index) = run.unit_index else {
            return;
        };
        self.record_dynamic_unit_execution(
            unit_index.as_usize(),
            attempted_entry,
            run.identity,
            run.entry,
            run.instruction_identities(),
            run.run,
            std::num::NonZeroU32::MIN,
        );
    }

    /// Record `iterations` activations a batch retired without dispatching,
    /// so execution evidence counts what the guest ran.
    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn record_admitted_counter_loop(
        &self,
        spin: &fn64_cpu_runtime::idle_spin::AdmittedCounterLoop,
        iterations: std::num::NonZeroU32,
    ) {
        self.record_dynamic_unit_execution(
            spin.unit_index().as_usize(),
            spin.entry(),
            spin.identity(),
            spin.entry(),
            spin.instruction_identities().iter().copied(),
            fn64_cpu_runtime::BlockRun::new(
                BlockExit::Yield(spin.entry()),
                fn64_cpu_runtime::idle_spin::IDLE_SPIN_ITERATION_INSTRUCTIONS,
            ),
            iterations,
        );
    }

    #[cfg(all(test, feature = "dynamic-mapped-runtime"))]
    pub(super) fn record_dynamic_execution(
        &self,
        attempted_entry: ExecutionKey,
        run: &fn64_cpu_runtime::DynamicMappedRunV1,
    ) {
        // An owned run carries no unit id; identity alone must find its slot.
        const NO_UNIT_ID: usize = 0;
        self.record_dynamic_unit_execution(
            NO_UNIT_ID,
            attempted_entry,
            run.identity,
            run.entry,
            run.instructions.iter().copied(),
            run.run,
            std::num::NonZeroU32::MIN,
        );
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    fn record_dynamic_unit_execution(
        &self,
        unit_id: usize,
        attempted_entry: ExecutionKey,
        identity: fn64_cpu_runtime::DynamicMappedUnitIdentityV1,
        admitted_entry: ExecutionKey,
        instructions: impl Iterator<Item = fn64_cpu_runtime::InstructionWordIdentity> + Clone,
        block_run: fn64_cpu_runtime::BlockRun,
        activations: std::num::NonZeroU32,
    ) {
        if !DYNAMIC_EXECUTION_TELEMETRY_ENABLED.with(Cell::get) {
            return;
        }
        let activations = u64::from(activations.get());
        let charged_instructions = activations * u64::from(block_run.instructions);
        let unsupported_exit = matches!(
            block_run.exit,
            BlockExit::Fault(CpuFault {
                kind: CpuFaultKind::UnsupportedInstruction { .. },
                ..
            })
        );
        let mutation_sequence = self
            .mutation_state
            .as_ref()
            .and_then(|state| state.borrow().entries.last().map(|entry| entry.sequence));
        let mut aggregates = self.dynamic_execution_aggregates.borrow_mut();
        let known = aggregates.find(unit_id, identity);
        let slot = if let Some(slot) = known {
            slot
        } else {
            if aggregates.aggregates.len() >= DYNAMIC_EXECUTION_AGGREGATE_CAPACITY {
                self.dynamic_dropped_identity_activations.set(
                    self.dynamic_dropped_identity_activations
                        .get()
                        .checked_add(activations)
                        .expect("dropped dynamic identity activation count overflow"),
                );
                self.dynamic_dropped_identity_charged_instructions.set(
                    self.dynamic_dropped_identity_charged_instructions
                        .get()
                        .checked_add(charged_instructions)
                        .expect("dropped dynamic identity instruction count overflow"),
                );
                if unsupported_exit {
                    self.dynamic_dropped_identity_unsupported_exits.set(
                        self.dynamic_dropped_identity_unsupported_exits
                            .get()
                            .checked_add(activations)
                            .expect("dropped dynamic identity unsupported-exit count overflow"),
                    );
                }
                return;
            }
            let aggregate = DynamicMappedExecutionAggregateV1 {
                identity,
                admitted_entry,
                instructions: instructions.clone().collect(),
                attempted_entries: Vec::new(),
                activations: 0,
                charged_instructions: 0,
                unsupported_exits: 0,
                first_mutation_sequence: mutation_sequence,
                last_mutation_sequence: mutation_sequence,
                last_exit: block_run.exit,
            };
            aggregates.insert(unit_id, aggregate)
        };
        let aggregate = &mut aggregates.aggregates[slot];
        assert_eq!(
            aggregate.admitted_entry.bank, admitted_entry.bank,
            "dynamic identity changed its content-derived bank"
        );
        assert!(
            aggregate
                .instructions
                .iter()
                .copied()
                .eq(instructions.clone()),
            "dynamic identity changed its physical instruction set: {:?} -> {:?}",
            aggregate.instructions,
            instructions.collect::<Vec<_>>()
        );
        if aggregate.attempted_entries.len() == 1
            && aggregate.attempted_entries[0].attempted_entry == attempted_entry
        {
            let entry = &mut aggregate.attempted_entries[0];
            entry.activations = entry
                .activations
                .checked_add(activations)
                .expect("dynamic attempted-entry activation count overflow");
            entry.charged_instructions = entry
                .charged_instructions
                .checked_add(charged_instructions)
                .expect("dynamic attempted-entry instruction count overflow");
            if unsupported_exit {
                entry.unsupported_exits = entry
                    .unsupported_exits
                    .checked_add(activations)
                    .expect("dynamic attempted-entry unsupported-exit count overflow");
            }
        } else {
            match aggregate
                .attempted_entries
                .binary_search_by_key(&attempted_entry, |entry| entry.attempted_entry)
            {
                Ok(index) => {
                    let entry = &mut aggregate.attempted_entries[index];
                    entry.activations = entry
                        .activations
                        .checked_add(activations)
                        .expect("dynamic attempted-entry activation count overflow");
                    entry.charged_instructions = entry
                        .charged_instructions
                        .checked_add(charged_instructions)
                        .expect("dynamic attempted-entry instruction count overflow");
                    if unsupported_exit {
                        entry.unsupported_exits = entry
                            .unsupported_exits
                            .checked_add(activations)
                            .expect("dynamic attempted-entry unsupported-exit count overflow");
                    }
                }
                Err(index)
                    if aggregate.attempted_entries.len()
                        < DYNAMIC_ATTEMPTED_ENTRIES_PER_AGGREGATE_CAPACITY =>
                {
                    aggregate.attempted_entries.insert(
                        index,
                        DynamicMappedEntryCountV1 {
                            attempted_entry,
                            activations,
                            charged_instructions,
                            unsupported_exits: if unsupported_exit { activations } else { 0 },
                        },
                    )
                }
                Err(_) => {
                    self.dynamic_dropped_attempted_entry_activations.set(
                        self.dynamic_dropped_attempted_entry_activations
                            .get()
                            .checked_add(activations)
                            .expect("dropped dynamic attempted-entry activation count overflow"),
                    );
                    self.dynamic_dropped_attempted_entry_charged_instructions
                        .set(
                            self.dynamic_dropped_attempted_entry_charged_instructions
                                .get()
                                .checked_add(charged_instructions)
                                .expect(
                                    "dropped dynamic attempted-entry instruction count overflow",
                                ),
                        );
                    if unsupported_exit {
                        self.dynamic_dropped_attempted_entry_unsupported_exits.set(
                            self.dynamic_dropped_attempted_entry_unsupported_exits
                                .get()
                                .checked_add(activations)
                                .expect(
                                    "dropped dynamic attempted-entry unsupported-exit count overflow",
                                ),
                        );
                    }
                }
            }
        }
        aggregate.activations = aggregate
            .activations
            .checked_add(activations)
            .expect("dynamic activation count overflow");
        aggregate.charged_instructions = aggregate
            .charged_instructions
            .checked_add(charged_instructions)
            .expect("dynamic retired-instruction count overflow");
        if unsupported_exit {
            aggregate.unsupported_exits = aggregate
                .unsupported_exits
                .checked_add(activations)
                .expect("dynamic unsupported-exit count overflow");
        }
        aggregate.last_mutation_sequence = mutation_sequence.or(aggregate.last_mutation_sequence);
        aggregate.last_exit = block_run.exit;
    }

    pub(super) fn mint_bootstrap_writer_completion(
        &self,
        storage: &[u8],
    ) -> Result<(), BootstrapWriterChannelCompletionErrorV1> {
        if self.dynamic_execution_installed() {
            return Err(BootstrapWriterChannelCompletionErrorV1::DynamicExecutionInstalled);
        }
        let bootstrap = self
            .bootstrap_evidence
            .as_ref()
            .expect("bootstrap writer completion requires bootstrap evidence");
        let state = self
            .mutation_state
            .as_ref()
            .expect("bootstrap writer completion requires mutation state")
            .borrow();
        let receipt = validate_bootstrap_writer_completion_state(
            self.writer_program_model_sha256,
            bootstrap,
            storage,
            &state,
        )?;
        let mut slot = self.bootstrap_writer_completion.borrow_mut();
        assert!(
            slot.is_none(),
            "bootstrap writer-channel completion authority was already minted"
        );
        *slot = Some(receipt);
        Ok(())
    }

    pub(super) fn begin_cpu_writer_runtime_trace_epoch(
        &self,
    ) -> Result<Option<CpuWriterRuntimeTraceEpochV1>, CpuWriterRuntimeStateErrorV1> {
        if self.cpu_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if self.dynamic_execution_installed() {
            return Err(CpuWriterRuntimeStateErrorV1::DynamicExecutionInstalled);
        }
        if self.bootstrap_evidence.is_none() {
            return Err(CpuWriterRuntimeStateErrorV1::NotValidatedOwnedBootstrap);
        }
        if !self.install.has_abi_host_catalog_authority() {
            return Err(CpuWriterRuntimeStateErrorV1::MissingAbiHostCatalogAuthority);
        }
        if !catalog_resolver_feature_lane_eligible(self.install.evidence().build_receipt) {
            return Err(CpuWriterRuntimeStateErrorV1::NonProductionAotBuild);
        }
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(CpuWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        validate_cpu_writer_quiescence(&state)?;
        drop(state);

        let epoch_id = next_cpu_writer_trace_epoch_id();
        self.cpu_writer_trace_epoch_id.set(Some(epoch_id));
        CPU_INSTRUCTION_STORE_TRACE.with(|trace| {
            *trace.borrow_mut() = Some(CpuInstructionStoreTraceV1 {
                epoch_id,
                events: Vec::new(),
            });
        });
        Ok(Some(CpuWriterRuntimeTraceEpochV1 {
            epoch_id,
            program_model_sha256: self.writer_program_model_sha256,
        }))
    }

    pub(super) fn take_cpu_writer_runtime_state(
        &self,
        epoch: &CpuWriterRuntimeTraceEpochV1,
        storage: &[u8],
        validated_owned_bootstrap: bool,
    ) -> Result<Option<ValidatedCpuWriterRuntimeStateReceiptV1>, CpuWriterRuntimeStateErrorV1> {
        if self.cpu_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if epoch.program_model_sha256 != self.writer_program_model_sha256
            || self.cpu_writer_trace_epoch_id.get() != Some(epoch.epoch_id)
        {
            return Err(CpuWriterRuntimeStateErrorV1::TraceEpochMismatch);
        }
        let trace = CPU_INSTRUCTION_STORE_TRACE.with(|trace| {
            let trace = trace.borrow();
            let trace = trace
                .as_ref()
                .ok_or(CpuWriterRuntimeStateErrorV1::TraceEpochNotArmed)?;
            if trace.epoch_id != epoch.epoch_id {
                return Err(CpuWriterRuntimeStateErrorV1::TraceEpochMismatch);
            }
            Ok(trace.events.clone())
        })?;
        let abi_host_catalog_receipt_sha256 =
            self.install.has_abi_host_catalog_authority().then(|| {
                self.install
                    .evidence()
                    .abi_host_catalog
                    .as_ref()
                    .expect("validated ABI host authority lost its evidence")
                    .receipt_sha256
            });
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(CpuWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        let receipt = validate_cpu_writer_runtime_state_v1(
            self.writer_program_model_sha256,
            resolver_install_definition_sha256(&self.install),
            abi_host_catalog_receipt_sha256,
            self.install.evidence().build_receipt,
            validated_owned_bootstrap,
            Some(epoch.epoch_id),
            storage,
            &state,
            &trace,
        )?;
        CPU_INSTRUCTION_STORE_TRACE.with(|trace| *trace.borrow_mut() = None);
        self.cpu_writer_trace_epoch_id.set(None);
        self.cpu_writer_runtime_state_taken.set(true);
        Ok(Some(receipt))
    }

    pub(super) fn begin_host_abi_writer_runtime_trace_epoch(
        &self,
    ) -> Result<Option<HostAbiWriterRuntimeTraceEpochV1>, HostAbiWriterRuntimeStateErrorV1> {
        if self.host_abi_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if self.dynamic_execution_installed() {
            return Err(HostAbiWriterRuntimeStateErrorV1::DynamicExecutionInstalled);
        }
        if self.bootstrap_evidence.is_none() {
            return Err(HostAbiWriterRuntimeStateErrorV1::NotValidatedOwnedBootstrap);
        }
        if !self.install.has_abi_host_catalog_authority() {
            return Err(HostAbiWriterRuntimeStateErrorV1::MissingAbiHostCatalogAuthority);
        }
        if !catalog_resolver_feature_lane_eligible(self.install.evidence().build_receipt) {
            return Err(HostAbiWriterRuntimeStateErrorV1::NonProductionAotBuild);
        }
        let mut state = self
            .mutation_state
            .as_ref()
            .ok_or(HostAbiWriterRuntimeStateErrorV1::Unsealed)?
            .borrow_mut();
        validate_host_abi_writer_quiescence(&state)?;
        let epoch_id = next_host_abi_writer_trace_epoch_id();
        state.host_abi_writer_trace = Some(HostAbiWriterTraceV1 {
            epoch_id,
            initial_journal_entry_count: u64::try_from(state.entries.len())
                .expect("Host ABI initial journal entry count exceeds u64"),
            events: Vec::new(),
        });
        Ok(Some(HostAbiWriterRuntimeTraceEpochV1 {
            epoch_id,
            program_model_sha256: self.writer_program_model_sha256,
        }))
    }

    pub(super) fn take_host_abi_writer_runtime_state(
        &self,
        epoch: &HostAbiWriterRuntimeTraceEpochV1,
        storage: &[u8],
        validated_owned_bootstrap: bool,
    ) -> Result<Option<ValidatedHostAbiWriterRuntimeStateReceiptV1>, HostAbiWriterRuntimeStateErrorV1>
    {
        if self.host_abi_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if epoch.program_model_sha256 != self.writer_program_model_sha256 {
            return Err(HostAbiWriterRuntimeStateErrorV1::TraceEpochMismatch);
        }
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(HostAbiWriterRuntimeStateErrorV1::Unsealed)?;
        let trace = state.borrow().host_abi_writer_trace.clone();
        if trace.as_ref().map(|trace| trace.epoch_id) != Some(epoch.epoch_id) {
            return Err(HostAbiWriterRuntimeStateErrorV1::TraceEpochMismatch);
        }
        let abi_host_catalog = self
            .install
            .evidence()
            .abi_host_catalog
            .as_ref()
            .filter(|_| self.install.has_abi_host_catalog_authority());
        let receipt = validate_host_abi_writer_runtime_state_v1(
            self.writer_program_model_sha256,
            resolver_install_definition_sha256(&self.install),
            abi_host_catalog,
            self.install.evidence().build_receipt,
            validated_owned_bootstrap,
            Some(epoch.epoch_id),
            storage,
            &state.borrow(),
            trace.as_ref(),
        )?;
        state.borrow_mut().host_abi_writer_trace = None;
        self.host_abi_writer_runtime_state_taken.set(true);
        Ok(Some(receipt))
    }

    pub(super) fn begin_rsp_writer_runtime_trace_epoch(
        &self,
    ) -> Result<Option<RspWriterRuntimeTraceEpochV1>, RspWriterRuntimeStateErrorV1> {
        if self.rsp_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if self.dynamic_execution_installed() {
            return Err(RspWriterRuntimeStateErrorV1::DynamicExecutionInstalled);
        }
        if self.bootstrap_evidence.is_none() {
            return Err(RspWriterRuntimeStateErrorV1::NotValidatedOwnedBootstrap);
        }
        if !self.install.has_abi_host_catalog_authority() {
            return Err(RspWriterRuntimeStateErrorV1::MissingAbiHostCatalogAuthority);
        }
        if !catalog_resolver_feature_lane_eligible(self.install.evidence().build_receipt) {
            return Err(RspWriterRuntimeStateErrorV1::NonProductionAotBuild);
        }
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(RspWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        validate_rsp_writer_quiescence(&state)?;
        drop(state);

        let epoch_id = next_rsp_writer_trace_epoch_id();
        self.rsp_writer_trace_epoch_id.set(Some(epoch_id));
        crate::task_dispatch::begin_rsp_writer_trace_v1(epoch_id);
        Ok(Some(RspWriterRuntimeTraceEpochV1 {
            epoch_id,
            program_model_sha256: self.writer_program_model_sha256,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn take_rsp_writer_runtime_state(
        &self,
        epoch: &RspWriterRuntimeTraceEpochV1,
        storage: &[u8],
        validated_owned_bootstrap: bool,
        pending_device_rsp_task: bool,
        pending_abi_rsp_work: bool,
    ) -> Result<Option<ValidatedRspWriterRuntimeStateReceiptV1>, RspWriterRuntimeStateErrorV1> {
        if self.rsp_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if epoch.program_model_sha256 != self.writer_program_model_sha256
            || self.rsp_writer_trace_epoch_id.get() != Some(epoch.epoch_id)
        {
            return Err(RspWriterRuntimeStateErrorV1::TraceEpochMismatch);
        }
        let trace = crate::task_dispatch::rsp_writer_trace_snapshot_v1(epoch.epoch_id)
            .ok_or(RspWriterRuntimeStateErrorV1::TraceEpochMismatch)?;
        let abi_host_catalog_receipt_sha256 =
            self.install.has_abi_host_catalog_authority().then(|| {
                self.install
                    .evidence()
                    .abi_host_catalog
                    .as_ref()
                    .expect("validated ABI host authority lost its evidence")
                    .receipt_sha256
            });
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(RspWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        let receipt = validate_rsp_writer_runtime_state_v1(
            self.writer_program_model_sha256,
            resolver_install_definition_sha256(&self.install),
            abi_host_catalog_receipt_sha256,
            self.install.evidence().build_receipt,
            validated_owned_bootstrap,
            Some(epoch.epoch_id),
            storage,
            &state,
            &trace,
            pending_device_rsp_task,
            pending_abi_rsp_work,
        )?;
        assert!(
            crate::task_dispatch::finish_rsp_writer_trace_v1(epoch.epoch_id),
            "validated RSP writer trace lost its exact epoch before consume"
        );
        self.rsp_writer_trace_epoch_id.set(None);
        self.rsp_writer_runtime_state_taken.set(true);
        Ok(Some(receipt))
    }

    pub(super) fn begin_rdp_renderer_writer_runtime_trace_epoch(
        &self,
    ) -> Result<Option<RdpRendererWriterRuntimeTraceEpochV1>, RdpRendererWriterRuntimeStateErrorV1>
    {
        if self.rdp_renderer_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if self.dynamic_execution_installed() {
            return Err(RdpRendererWriterRuntimeStateErrorV1::DynamicExecutionInstalled);
        }
        if self.bootstrap_evidence.is_none() {
            return Err(RdpRendererWriterRuntimeStateErrorV1::NotValidatedOwnedBootstrap);
        }
        if !self.install.has_abi_host_catalog_authority() {
            return Err(RdpRendererWriterRuntimeStateErrorV1::MissingAbiHostCatalogAuthority);
        }
        if !catalog_resolver_feature_lane_eligible(self.install.evidence().build_receipt) {
            return Err(RdpRendererWriterRuntimeStateErrorV1::NonProductionAotBuild);
        }
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(RdpRendererWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        validate_rdp_renderer_writer_quiescence(&state)?;
        let initial_journal_entry_count = u64::try_from(state.entries.len())
            .expect("RDP renderer initial journal entry count exceeds u64");
        let next_journal_entry_index = state.entries.len();
        drop(state);

        // Interleaving closed: OS thread A can retain a move-only epoch while
        // OS thread B installs an identical program model. A thread-local
        // counter could mint the same identity in both threads, allowing A's
        // token to consume B's trace arm; this process-global epoch cannot.
        let epoch_id = next_rdp_renderer_writer_trace_epoch_id();
        self.rdp_renderer_writer_trace_epoch_id.set(Some(epoch_id));
        RDP_RENDERER_WRITER_TRACE.with(|trace| {
            *trace.borrow_mut() = Some(RdpRendererWriterTraceV1 {
                epoch_id,
                program_model_sha256: self.writer_program_model_sha256,
                initial_journal_entry_count,
                next_journal_entry_index,
                publications: Vec::new(),
                rejected_journal_sequences: Vec::new(),
            });
        });
        Ok(Some(RdpRendererWriterRuntimeTraceEpochV1 {
            epoch_id,
            program_model_sha256: self.writer_program_model_sha256,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn take_rdp_renderer_writer_runtime_state(
        &self,
        epoch: &RdpRendererWriterRuntimeTraceEpochV1,
        storage: &[u8],
        validated_owned_bootstrap: bool,
        pending_device_rsp_task: bool,
        pending_device_dpc_transaction: bool,
        pending_device_dp_completion: bool,
        pending_abi_renderer_work: bool,
    ) -> Result<
        Option<ValidatedRdpRendererWriterRuntimeStateReceiptV1>,
        RdpRendererWriterRuntimeStateErrorV1,
    > {
        if self.rdp_renderer_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if epoch.program_model_sha256 != self.writer_program_model_sha256
            || self.rdp_renderer_writer_trace_epoch_id.get() != Some(epoch.epoch_id)
        {
            return Err(RdpRendererWriterRuntimeStateErrorV1::TraceEpochMismatch);
        }
        let trace = RDP_RENDERER_WRITER_TRACE.with(|trace| {
            trace
                .borrow()
                .clone()
                .ok_or(RdpRendererWriterRuntimeStateErrorV1::TraceEpochNotArmed)
        })?;
        let abi_host_catalog_receipt_sha256 =
            self.install.has_abi_host_catalog_authority().then(|| {
                self.install
                    .evidence()
                    .abi_host_catalog
                    .as_ref()
                    .expect("validated ABI host authority lost its evidence")
                    .receipt_sha256
            });
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(RdpRendererWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        let receipt = validate_rdp_renderer_writer_runtime_state_v1(
            self.writer_program_model_sha256,
            resolver_install_definition_sha256(&self.install),
            abi_host_catalog_receipt_sha256,
            self.install.evidence().build_receipt,
            validated_owned_bootstrap,
            epoch,
            storage,
            &state,
            &trace,
            pending_device_rsp_task,
            pending_device_dpc_transaction,
            pending_device_dp_completion,
            pending_abi_renderer_work,
        )?;
        RDP_RENDERER_WRITER_TRACE.with(|trace| *trace.borrow_mut() = None);
        self.rdp_renderer_writer_trace_epoch_id.set(None);
        self.rdp_renderer_writer_runtime_state_taken.set(true);
        Ok(Some(receipt))
    }

    pub(super) fn begin_pi_writer_runtime_trace_epoch(
        &self,
        pending_device_pi: bool,
        pending_abi_pi: bool,
        pending_pi_interrupt: bool,
    ) -> Result<Option<PiWriterRuntimeTraceEpochV1>, PiWriterRuntimeStateErrorV1> {
        if self.pi_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if self.dynamic_execution_installed() {
            return Err(PiWriterRuntimeStateErrorV1::DynamicExecutionInstalled);
        }
        if self.bootstrap_evidence.is_none() {
            return Err(PiWriterRuntimeStateErrorV1::NotValidatedOwnedBootstrap);
        }
        if !self.install.has_abi_host_catalog_authority() {
            return Err(PiWriterRuntimeStateErrorV1::MissingAbiHostCatalogAuthority);
        }
        if !catalog_resolver_feature_lane_eligible(self.install.evidence().build_receipt) {
            return Err(PiWriterRuntimeStateErrorV1::NonProductionAotBuild);
        }
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(PiWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        validate_pi_writer_quiescence(&state)?;
        if pending_device_pi {
            return Err(PiWriterRuntimeStateErrorV1::PendingDevicePi);
        }
        if pending_abi_pi {
            return Err(PiWriterRuntimeStateErrorV1::PendingAbiPi);
        }
        if pending_pi_interrupt {
            return Err(PiWriterRuntimeStateErrorV1::PendingPiInterrupt);
        }
        drop(state);

        let epoch_id = next_pi_writer_trace_epoch_id();
        self.pi_writer_trace_epoch_id.set(Some(epoch_id));
        Ok(Some(PiWriterRuntimeTraceEpochV1 {
            epoch_id,
            program_model_sha256: self.writer_program_model_sha256,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn take_pi_writer_runtime_state(
        &self,
        epoch: &PiWriterRuntimeTraceEpochV1,
        storage: &[u8],
        validated_owned_bootstrap: bool,
        trace: &[fn64_runtime::DeviceTraceEvent],
        pending_device_pi: bool,
        pending_abi_pi: bool,
    ) -> Result<Option<ValidatedPiWriterRuntimeStateReceiptV1>, PiWriterRuntimeStateErrorV1> {
        if self.pi_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if epoch.program_model_sha256 != self.writer_program_model_sha256
            || self.pi_writer_trace_epoch_id.get() != Some(epoch.epoch_id)
        {
            return Err(PiWriterRuntimeStateErrorV1::TraceEpochMismatch);
        }
        let abi_host_catalog_receipt_sha256 =
            self.install.has_abi_host_catalog_authority().then(|| {
                self.install
                    .evidence()
                    .abi_host_catalog
                    .as_ref()
                    .expect("validated ABI host authority lost its evidence")
                    .receipt_sha256
            });
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(PiWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        let receipt = validate_pi_writer_runtime_state_v1(
            self.writer_program_model_sha256,
            resolver_install_definition_sha256(&self.install),
            abi_host_catalog_receipt_sha256,
            self.install.evidence().build_receipt,
            validated_owned_bootstrap,
            Some(epoch.epoch_id),
            storage,
            &state,
            trace,
            pending_device_pi,
            pending_abi_pi,
        )?;
        self.pi_writer_trace_epoch_id.set(None);
        self.pi_writer_runtime_state_taken.set(true);
        Ok(Some(receipt))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn take_si_writer_runtime_state(
        &self,
        storage: &[u8],
        validated_owned_bootstrap: bool,
        trace: &[fn64_runtime::DeviceTraceEvent],
        pending_device_si: bool,
        pending_abi_si: bool,
    ) -> Result<Option<ValidatedSiWriterRuntimeStateReceiptV1>, SiWriterRuntimeStateErrorV1> {
        if self.si_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if self.dynamic_execution_installed() {
            return Err(SiWriterRuntimeStateErrorV1::DynamicExecutionInstalled);
        }
        let abi_host_catalog_receipt_sha256 =
            self.install.has_abi_host_catalog_authority().then(|| {
                self.install
                    .evidence()
                    .abi_host_catalog
                    .as_ref()
                    .expect("validated ABI host authority lost its evidence")
                    .receipt_sha256
            });
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(SiWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        let receipt = validate_si_writer_runtime_state_v1(
            self.writer_program_model_sha256,
            resolver_install_definition_sha256(&self.install),
            abi_host_catalog_receipt_sha256,
            self.install.evidence().build_receipt,
            validated_owned_bootstrap,
            storage,
            &state,
            trace,
            pending_device_si,
            pending_abi_si,
        )?;
        self.si_writer_runtime_state_taken.set(true);
        Ok(Some(receipt))
    }

    pub(super) fn begin_sp_writer_runtime_trace_epoch(
        &self,
    ) -> Result<Option<SpWriterRuntimeTraceEpochV1>, SpWriterRuntimeStateErrorV1> {
        if self.sp_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if self.dynamic_execution_installed() {
            return Err(SpWriterRuntimeStateErrorV1::DynamicExecutionInstalled);
        }
        if self.bootstrap_evidence.is_none() {
            return Err(SpWriterRuntimeStateErrorV1::NotValidatedOwnedBootstrap);
        }
        if !self.install.has_abi_host_catalog_authority() {
            return Err(SpWriterRuntimeStateErrorV1::MissingAbiHostCatalogAuthority);
        }
        if !catalog_resolver_feature_lane_eligible(self.install.evidence().build_receipt) {
            return Err(SpWriterRuntimeStateErrorV1::NonProductionAotBuild);
        }
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(SpWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        if !state.sealed || state.expected_sha256.is_none() {
            return Err(SpWriterRuntimeStateErrorV1::Unsealed);
        }
        if state.poison.is_some() {
            return Err(SpWriterRuntimeStateErrorV1::Poisoned);
        }
        match pending_executable_write_violation() {
            Some(PendingWriteViolation::Physical) => {
                return Err(SpWriterRuntimeStateErrorV1::PendingPhysicalWrites)
            }
            Some(PendingWriteViolation::Attributed) => {
                return Err(SpWriterRuntimeStateErrorV1::PendingAttributedWrites)
            }
            None => {}
        }
        if !state.host_transactions.is_empty() {
            return Err(SpWriterRuntimeStateErrorV1::OpenHostTransactions);
        }
        if state.active_child_transaction.is_some() {
            return Err(SpWriterRuntimeStateErrorV1::ActiveChildTransaction);
        }
        drop(state);

        let epoch_id = next_sp_writer_trace_epoch_id();
        self.sp_writer_trace_epoch_id.set(Some(epoch_id));
        Ok(Some(SpWriterRuntimeTraceEpochV1 {
            epoch_id,
            program_model_sha256: self.writer_program_model_sha256,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn take_sp_writer_runtime_state(
        &self,
        epoch: &SpWriterRuntimeTraceEpochV1,
        storage: &[u8],
        validated_owned_bootstrap: bool,
        trace: &[fn64_runtime::DeviceTraceEvent],
        pending_device_sp_dma: bool,
        pending_device_sp_task: bool,
        pending_abi_sp_work: bool,
    ) -> Result<Option<ValidatedSpWriterRuntimeStateReceiptV1>, SpWriterRuntimeStateErrorV1> {
        if self.sp_writer_runtime_state_taken.get() {
            return Ok(None);
        }
        if epoch.program_model_sha256 != self.writer_program_model_sha256
            || self.sp_writer_trace_epoch_id.get() != Some(epoch.epoch_id)
        {
            return Err(SpWriterRuntimeStateErrorV1::TraceEpochMismatch);
        }
        let abi_host_catalog_receipt_sha256 =
            self.install.has_abi_host_catalog_authority().then(|| {
                self.install
                    .evidence()
                    .abi_host_catalog
                    .as_ref()
                    .expect("validated ABI host authority lost its evidence")
                    .receipt_sha256
            });
        let state = self
            .mutation_state
            .as_ref()
            .ok_or(SpWriterRuntimeStateErrorV1::Unsealed)?
            .borrow();
        let receipt = validate_sp_writer_runtime_state_v1(
            self.writer_program_model_sha256,
            resolver_install_definition_sha256(&self.install),
            abi_host_catalog_receipt_sha256,
            self.install.evidence().build_receipt,
            validated_owned_bootstrap,
            Some(epoch.epoch_id),
            storage,
            &state,
            trace,
            pending_device_sp_dma,
            pending_device_sp_task,
            pending_abi_sp_work,
        )?;
        self.sp_writer_trace_epoch_id.set(None);
        self.sp_writer_runtime_state_taken.set(true);
        Ok(Some(receipt))
    }

    pub(super) fn resolve_entry(&self, target_pc: GuestPc) -> Result<ExecutionKey, CpuFault> {
        if let Some(generations) = &self.generations {
            return self
                .install
                .resolve_entry_with_generations(target_pc, &generations.borrow());
        }
        self.install.resolve_entry(target_pc)
    }

    /// The program behind the install never changes; only its generations do.
    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn static_catalog_revision(&self) -> fn64_cpu_runtime::StaticCatalogRevision {
        fn64_cpu_runtime::StaticCatalogRevision::new(
            self.generations
                .as_ref()
                .map_or(0, |generations| generations.borrow().revision()),
        )
    }

    #[cfg(all(feature = "dynamic-mapped-runtime", not(feature = "turn-check")))]
    pub(super) fn static_pc_bounds(&self) -> Option<(u32, u32)> {
        let prog = self.install.program.virtual_pc_bounds();
        let gens = self
            .generations
            .as_ref()
            .and_then(|g| g.borrow().virtual_pc_bounds());
        match (prog, gens) {
            (Some((a0, a1)), Some((b0, b1))) => Some((a0.min(b0), a1.max(b1))),
            (Some(bounds), None) | (None, Some(bounds)) => Some(bounds),
            (None, None) => None,
        }
    }

    #[cfg(all(feature = "dynamic-mapped-runtime", not(feature = "turn-check")))]
    #[inline]
    pub(super) fn has_active_host_bindings(&self) -> bool {
        !self.install.host_functions.is_empty() || self.dynamic_host_bindings_installed()
    }

    #[cfg(all(feature = "dynamic-mapped-runtime", not(feature = "turn-check")))]
    #[inline]
    pub(super) fn dynamic_execution_telemetry_enabled() -> bool {
        DYNAMIC_EXECUTION_TELEMETRY_ENABLED.with(Cell::get)
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn probe_transfer(
        &self,
        source_bank: BankId,
        target_pc: GuestPc,
    ) -> Result<Option<ExecutionKey>, CpuFault> {
        let generations = self.generations.as_ref().map(|catalog| catalog.borrow());
        self.install
            .program
            .probe_transfer(source_bank, target_pc, generations.as_deref())
    }

    /// Whether a dynamic block running from `source_bank` ends before `pc`.
    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn ends_dynamic_block(&self, source_bank: BankId, pc: GuestPc) -> bool {
        if self.install.program.uses_dynamic_turns() {
            // K10's dynamic control installs only its withheld entry. Stopping
            // before every compiled word here loses interlocks on fallback.
            return pc == self.install.entry().pc;
        }
        let resolved = self.probe_transfer(source_bank, pc);
        match (&self.install.overlays, &self.generations) {
            (Some(overlays), Some(generations)) => {
                overlays.ends_dynamic_block(&generations.borrow(), resolved, pc)
            }
            _ => !matches!(resolved, Ok(None)),
        }
    }

    pub(super) fn resolve_transfer(
        &self,
        source_bank: BankId,
        target_pc: GuestPc,
    ) -> Result<ExecutionKey, CpuFault> {
        if let Some(generations) = &self.generations {
            return self.install.resolve_transfer_with_generations(
                source_bank,
                target_pc,
                &generations.borrow(),
            );
        }
        self.install.resolve_transfer(source_bank, target_pc)
    }

    pub(super) fn resolve_call(
        &self,
        source_bank: BankId,
        target_pc: GuestPc,
    ) -> Result<CatalogCallResolutionV1, CpuFault> {
        if let Some(host) = self.install.resolve_host(target_pc.get()) {
            Ok(CatalogCallResolutionV1::Host(host))
        } else {
            self.resolve_transfer(source_bank, target_pc)
                .map(CatalogCallResolutionV1::Guest)
        }
    }

    /// Whether the dynamic lane would run `pc` in a build without native overlays:
    /// the code at it is an overlay image's or a resident gap's.
    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn stands_in_for_a_dynamic_block(&self, pc: GuestPc) -> bool {
        let Some(overlays) = &self.install.overlays else {
            return false;
        };
        overlays.in_resident_gap(pc.get())
            || (self.generations.as_ref())
                .is_some_and(|generations| generations.borrow().covers(pc))
    }

    /// Which of the two instances of the block dispatcher runs this install.
    #[inline]
    fn dispatches_native_images(&self) -> bool {
        #[cfg(test)]
        if let Some(forced) = FORCE_NATIVE_IMAGE_DISPATCH.get() {
            return forced;
        }
        self.install.overlays.is_some()
    }

    pub(super) fn dispatch_exposing_exceptions_at_budget(
        &self,
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> Result<fn64_cpu_runtime::DispatchRun, fn64_cpu_runtime::DispatchError> {
        // Exact re-entrancy closed: AOT static dispatch -> guest raw SP_STATUS
        // MMIO under GuestKernel -> dispatch_lle::run_segment ->
        // CatalogNestedWriterTransactionV1::commit -> generations.borrow_mut().
        // Borrowing `self.generations` only inside transfer resolution ensures
        // no immutable borrow is held while generated guest code executes, and
        // `TranslatedDispatchGuard` preserves any pending `ExecutableWrite`
        // boundary across that synchronous nested commit until the runner exits.
        let _dispatch_guard = super::execution::TranslatedDispatchGuard::enter();
        if let Some(generations) = &self.generations {
            if self.dispatches_native_images() {
                return self.install.dispatch_native_images_at_budget(
                    entry,
                    self,
                    generations.as_ref(),
                    budget,
                    ctx,
                    mem,
                );
            }
            return self
                .install
                .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                    entry,
                    self,
                    generations.as_ref(),
                    budget,
                    ctx,
                    mem,
                );
        }
        self.install
            .dispatch_exposing_exceptions_at_budget(entry, self, budget, ctx, mem)
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn reserves_bank(&self, bank: BankId) -> bool {
        if let Some(generations) = &self.generations {
            return self
                .install
                .reserves_bank_with_generations(bank, &generations.borrow());
        }
        self.install.reserves_bank(bank)
    }

    pub(super) fn sync_tlb_context(&self, ctx: &RsContext) {
        if let Some(generations) = &self.generations {
            let mut gen_ref = generations.borrow_mut();
            let retired = gen_ref.sync_tlb_context(ctx);
            if !retired.is_empty() && self.install.overlays.is_some() {
                sync_active_native_image_ranges(&gen_ref);
            }
        }
    }

    pub(super) fn activate_for_fetch(
        &self,
        target_pc: GuestPc,
        ctx: &RsContext,
        mem: &Rdram<'_>,
    ) -> Result<ExecutionKey, GenerationLookupError> {
        let mut generations = self
            .generations
            .as_ref()
            .ok_or(GenerationLookupError::UnmappedPc { pc: target_pc })?
            .borrow_mut();
        let retired = generations.sync_tlb_context(ctx);
        if !retired.is_empty() && self.install.overlays.is_some() {
            sync_active_native_image_ranges(&generations);
        }
        let has_tlb_generations = generations.has_tlb_mapped_generations();
        let overlays = if has_tlb_generations {
            None
        } else {
            self.install.overlays.as_ref()
        };
        let evidence = self.install.program_evidence();
        if let Some(miss) = overlays
            .and_then(|overlays| overlays.known_miss(&generations, evidence, target_pc, mem))
        {
            return Err(miss);
        }
        let mut activate = || {
            generations
                .activate_for_fetch_with_tlb_context(target_pc, ctx, mem)
                .map(|resolution| resolution.entry)
                .inspect_err(|&miss| {
                    if let Some(overlays) = overlays {
                        overlays.remember_miss(&generations, evidence, target_pc, mem, miss);
                    }
                })
        };
        let result = if overlays.is_some() {
            crate::task_dispatch::measure_native_image(activate)
        } else {
            activate()
        };
        if result.is_ok() && self.install.overlays.is_some() {
            sync_active_native_image_ranges(&generations);
        }
        result
    }

    /// Drop the native overlays a renderer, RSP or save-state copy replaced. The
    /// next fetch selects again from the live bytes.
    pub(super) fn retire_changed_overlays(&self, storage: &[u8]) {
        if let (Some(overlays), Some(generations)) = (&self.install.overlays, &self.generations) {
            let evidence = self.install.program_evidence();
            crate::task_dispatch::measure_native_image(|| {
                overlays.retire_changed_images(&mut generations.borrow_mut(), evidence, storage);
            });
        }
    }

    /// Snapshot the watched region so a C shim's writes can be declared.
    ///
    /// Generated C shims receive a raw `rdram` pointer and write guest memory
    /// directly, below every attributed store path, so nothing declares for
    /// them. A raw-write watch caught exactly that: a single-byte store to
    /// `0x0009b0b3` from `call_c` with no covering declaration, which the next
    /// dispatch correctly reported as an unjournaled mutation.
    ///
    /// Returns `None` when there is no mutation state to declare against.
    //
    // Deliberately kept with no caller. `docs/plans/rdram-write-attribution-
    // audit.md`'s remediation item 2 names this method and its
    // `declare_host_shim_writes` partner verbatim as the mechanism that
    // replaces `Rdram::as_mut_slice` (still live at
    // its call site in `crates/fn64-abi/src/recompiled/runners.rs`) with a scoped
    // `as_mut_ptr_for_c_shim(channel)`. That work is open, not abandoned:
    // whoever closes audit item 2 is the expected caller. The audit's own
    // "zero non-test callers" note stays accurate until then.
    #[allow(dead_code)]
    pub(super) fn snapshot_for_host_shim(&self, mem: &Rdram<'_>) -> Option<Vec<Vec<u8>>> {
        let state = self.mutation_state.as_ref()?;
        if !state.borrow().sealed {
            return None;
        }
        let view = fn64_runtime::RdramView::from_storage(mem.as_slice());
        Some(state.borrow().read_snapshot_from_view(&view))
    }

    /// Declare every watched byte a C shim changed, as `HostAbi`.
    ///
    /// Pairs with [`Self::snapshot_for_host_shim`] taken before the call. The
    /// shim's own writes are invisible to attribution, so the diff across the
    /// call IS the declaration.
    //
    // Kept for the same reason as `snapshot_for_host_shim` above: the two are
    // one API, and `rdram-write-attribution-audit.md` item 2 is the open work
    // that wires them.
    #[allow(dead_code)]
    pub(super) fn declare_host_shim_writes(&self, before: Option<Vec<Vec<u8>>>, mem: &Rdram<'_>) {
        let (Some(before), Some(state)) = (before, self.mutation_state.as_ref()) else {
            return;
        };
        let view = fn64_runtime::RdramView::from_storage(mem.as_slice());
        let after = state.borrow().read_snapshot_from_view(&view);
        // Compare against the pre-call snapshot rather than `expected`: only
        // what THIS shim changed belongs to it.
        let mut changed = Vec::new();
        for ((range, before_bytes), after_bytes) in
            state.borrow().watched.iter().zip(&before).zip(&after)
        {
            if before_bytes == after_bytes {
                continue;
            }
            let mut index = 0usize;
            while index < after_bytes.len() {
                if before_bytes[index] == after_bytes[index] {
                    index += 1;
                    continue;
                }
                let start = index;
                while index < after_bytes.len() && before_bytes[index] != after_bytes[index] {
                    index += 1;
                }
                changed.push((
                    range.physical_start + start as u32,
                    range.physical_start + index as u32,
                ));
            }
        }
        super::exception_forensics::publish_batch(
            Some(view),
            changed.iter().copied(),
            fn64_cpu_runtime::notify_host_abi_write,
        );
    }

    pub(super) fn reconcile_before_dispatch(&self, mem: &Rdram<'_>) {
        let proven_clean = clean_handoff::take_proven_clean_for_next_reconcile();
        let Some(state) = &self.mutation_state else {
            return;
        };
        // This runs at EVERY dispatch boundary over the 1 MiB boot bank, and
        // profiling put it at 1055 of 2627 samples once the hash moved to the
        // hardware backend. `reconcile_before_dispatch_with` reads through a
        // per-byte closure -- a bounds check and a lane XOR per byte -- which
        // `read_snapshot_from_view` already replaces with a word-wise copy.
        // Its own doc comment says the hot paths should use it; this is the
        // hot path.
        // Sealing must always happen: it establishes the baseline the journal
        // and the receipts are bound to, and it early-returns once sealed.
        state
            .borrow_mut()
            .seal_with(|physical| mem.load_bu(0xffff_ffff_8000_0000 | u64::from(physical)));
        // The COMPARISON is what costs. It only asserts that no undeclared
        // write occurred, which write attribution already guarantees, so it is
        // skippable in a lane meant to be played. See
        // `continuous_snapshot_enabled`.
        if !continuous_snapshot_enabled() {
            return;
        }
        if proven_clean {
            let state_ref = state.borrow();
            state_ref.assert_not_poisoned();
            assert!(
                state_ref.sealed,
                "canonical executable mutation state is not sealed"
            );
            let pending = PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|writes| writes.borrow().len());
            assert_eq!(
                pending, 0,
                "canonical executable dispatch attempted with {pending} attributed write(s) not yet invalidated"
            );
            #[cfg(debug_assertions)]
            {
                let view = fn64_runtime::RdramView::from_storage(mem.as_slice());
                debug_assert!(
                    state_ref.full_scan_matches_view(&view),
                    "clean-handoff reconcile disagreed with live RDRAM"
                );
            }
            return;
        }
        let view = fn64_runtime::RdramView::from_storage(mem.as_slice());
        if state.borrow().reconcile_matched_before_dispatch(&view) {
            // Just proved the region equals the baseline, which is exactly
            // `arm`'s precondition -- and re-arming here is not optional. The
            // comparison DISARMED the barrier to read the dirty set, so
            // returning without arming leaves it down, and every page written
            // afterwards accumulates into the next boundary's set instead of
            // being cleared by a fresh window.
            self.arm_barrier_over_clean_region();
            return;
        }
        let snapshot = state.borrow().read_snapshot_from_view(&view);
        state
            .borrow_mut()
            .reconcile_snapshot_before_dispatch(snapshot);
        self.arm_barrier_over_clean_region();
    }

    /// Reconcile before dispatch with a word-wise snapshot.
    ///
    /// `seal_with` still needs a byte reader; only the per-dispatch 1 MiB
    /// snapshot moves to the view. For callers that hold the RDRAM allocation
    /// but not an `Rdram` -- the scheduler mirror in `execution.rs` is the hot
    /// one, running at every thread selection.
    ///
    /// # Why this one is NOT gated, though gating it would be safe
    ///
    /// This is the SCHEDULER-MIRROR reconcile, measured at **8.43 ms per
    /// WM2000 render field -- 23.8% of the field**, the single largest named
    /// line in `executor_ns`'s split. Unlike its twin
    /// [`Self::reconcile_before_dispatch`], it runs `matches_view`
    /// unconditionally rather than behind [`continuous_snapshot_enabled`].
    ///
    /// **That asymmetry was tried as an optimization and measured as nothing.**
    /// Gating this comparison too (2026-08-08) moved the render field
    /// **+0.145 ms, sd 0.365, signs spanning both directions over two
    /// interleaved reps** -- a null -- while being guest byte-identical. It was
    /// reverted on "buys nothing", not on "costs": a change that moves no
    /// measurable time but adds a divergent verification lane is not worth
    /// carrying. See perf-method.md, "MEASURED, AND REVERTED: gating the mirror
    /// comparison buys NOTHING".
    ///
    /// **Do not re-derive this.** Three things are already established:
    ///
    /// 1. **It is SAFE to gate.** `reconcile_snapshot_before_dispatch` takes
    ///    `&mut self` and mutates nothing on a pass -- asserts, snapshot
    ///    dropped; a mismatch only poisons before it panics (#355). It is a
    ///    pure detector. That proof stands; it just did not
    ///    imply a benefit (perf-method rules 23 and 24).
    /// 2. **The comparison has a SECOND CONSUMER.** `matches_view` reaches
    ///    `write_barrier::guard::with_dirty_spans`, which is *consuming*: it
    ///    disarms and takes the pending dirty set, which is what leaves
    ///    `dirty_len == 0` so that `arm()` can skip re-issuing `mprotect`.
    ///    Gating the comparison stops that drain. The effect is real in the
    ///    source but bounded under ~0.4 ms/field by the measurement above.
    /// 3. **Most of the 8.43 ms is therefore NOT this comparison**, since
    ///    removing it changes nothing measurable.
    ///
    /// Sealing always happens regardless -- it establishes the baseline the
    /// journal and receipts bind to, and early-returns once sealed. And
    /// `arm_barrier_over_clean_region` must always run: the comparison disarms
    /// the barrier to read the dirty set, so skipping the re-arm would leave it
    /// down and let later writes accumulate into the next boundary instead of
    /// being cleared by a fresh window.
    pub(super) fn reconcile_before_dispatch_from_view(
        &self,
        view: &fn64_runtime::RdramView<'_>,
        mut read_physical_byte: impl FnMut(u32) -> u8,
    ) {
        let Some(state) = &self.mutation_state else {
            return;
        };
        state.borrow_mut().seal_with(&mut read_physical_byte);
        // Census the outcome using the single `reconcile_matched_before_dispatch`
        // call rather than reading the consuming write barrier twice.
        let matched = state.borrow().reconcile_matched_before_dispatch(view);
        if mirror_reconcile_census::enabled() {
            mirror_reconcile_census::note(matched);
        }
        if matched {
            self.arm_barrier_over_clean_region();
            return;
        }
        let snapshot = state.borrow().read_snapshot_from_view(view);
        // Panics on ANY difference, so reaching the next line means the region
        // equals the baseline -- `arm`'s precondition, established by the
        // absence of a panic rather than by a comparison of our own.
        state
            .borrow_mut()
            .reconcile_snapshot_before_dispatch(snapshot);
        self.arm_barrier_over_clean_region();
    }

    /// Start a host-ABI mutation transaction. Returns `(token, verified_clean)`,
    /// where `verified_clean` is `true` only when `reconcile_before_dispatch`
    /// actually verified `live == expected` (i.e. `continuous_snapshot_enabled`
    /// is on).
    pub(super) fn begin_host_abi_transaction(
        &self,
        target: GuestPc,
        resume: ExecutionKey,
        mem: &Rdram<'_>,
    ) -> (Option<HostMutationTransactionTokenV1>, bool) {
        let Some(state) = &self.mutation_state else {
            return (None, false);
        };
        let thread = crate::current_thread_id("catalog host mutation transaction");
        if let Some(outer) = state.borrow().active_host_transaction(thread) {
            self.flush_host_abi_transaction(outer, mem);
        }
        self.reconcile_before_dispatch(mem);
        let pending = PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|events| events.borrow().len());
        assert_eq!(
            pending, 0,
            "catalog host transaction began with {pending} uncommitted child writer event(s)"
        );
        let token = state
            .borrow_mut()
            .begin_host_transaction(thread, target, resume);
        (Some(token), continuous_snapshot_enabled())
    }

    /// Flush the host-ABI transaction, plus the RDRAM view when the caller
    /// has one.
    ///
    /// The changed-range list is all this needs; the full snapshot was only
    /// ever the way to get it. `changed_ranges_from_view` produces exactly the
    /// same ranges in the same order -- the equivalence is asserted by
    /// `changed_ranges_from_view_matches_the_copying_path` -- with one
    /// `memcmp` per watched range instead of rebuilding the region through a
    /// per-byte closure. On WM2000 that region is the 1 MiB boot bank and this
    /// runs at every HostAbi boundary; profiling attributed 90.7% of self time
    /// here once the device-time and host-memory paths were converted.
    ///
    /// `None` from the view path means a watched byte is outside storage, and
    /// the copying path is kept for exactly that case: it raises the panic
    /// that owes.
    fn flush_host_abi_transaction_inner(
        &self,
        token: HostMutationTransactionTokenV1,
        mut read_physical_byte: impl FnMut(u32) -> u8,
        view: Option<&fn64_runtime::RdramView<'_>>,
        write_bound: clean_handoff::HostWriteBound,
    ) {
        let state = self
            .mutation_state
            .as_ref()
            .expect("host transaction exists without canonical mutation state");
        state.borrow().assert_active_host_transaction(token);
        let pending = PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|events| events.borrow().len());
        assert_eq!(
            pending, 0,
            "catalog host transaction {} reached an ordering boundary with {pending} uncommitted child writer event(s)",
            token.transaction_id
        );
        // `reusable_changed` is `Some` only when the view path answered. The
        // copying fallback below is the unmapped-byte case, where the callee
        // must run its own path so the owed panic is raised by the code that
        // owes it.
        let view_changed = view.and_then(|view| {
            let state_ref = state.borrow();
            match write_bound {
                clean_handoff::HostWriteBound::Unchanged if state_ref.sealed => Some(Vec::new()),
                clean_handoff::HostWriteBound::ExactRange(start, end) if start < end => {
                    state_ref.changed_ranges_in_spans(view, &[(start, end)])
                }
                clean_handoff::HostWriteBound::ExactRange(_, _) if state_ref.sealed => {
                    Some(Vec::new())
                }
                _ => state_ref.changed_ranges_from_view(view),
            }
        });
        let (changed, reusable_changed) = match view_changed {
            Some(changed) => (changed.clone(), Some(changed)),
            None => {
                let snapshot = state.borrow().read_snapshot(&mut read_physical_byte);
                (state.borrow().current_changed_ranges(&snapshot), None)
            }
        };
        let first_new_entry = state.borrow().entries.len();
        super::exception_forensics::publish_batch(
            view.copied(),
            changed.iter().copied(),
            fn64_cpu_runtime::notify_host_abi_write,
        );
        match (view, reusable_changed) {
            (Some(view), Some(changed)) => {
                // Hand down the changed list computed at the top of this
                // function instead of letting the callee rediscover it.
                //
                // The callee's own path is two more full scans of the same
                // region: `matches_view` (one `memcmp` per watched range), and
                // on a miss `changed_ranges_from_view` again. On WM2000 that
                // region is the 1 MiB boot bank and this runs at every HostAbi
                // boundary, so the redundant pair was ~7% of total runtime.
                //
                // Reuse is sound only if watched RDRAM cannot have changed
                // between the two scans. The only thing that runs in between is
                // the `notify_host_abi_write` batch above, and that writes no
                // guest memory: it is `notify_attributed_guest_write`
                // (`fn64-cpu-runtime` `runtime/host.rs:464`), whose entire body is
                // `mark_guest_write_pages` (a page-epoch counter),
                // `WRITE_OBSERVER` (pushes onto the pending queues), and
                // `request_guest_write_boundary` (sets a thread-local flag).
                // None of the three touches RDRAM.
                //
                // `debug_assert` re-derives the list in debug builds and
                // requires it to be identical, so a future writer added to that
                // loop fails loudly in the test suite rather than silently
                // reusing a stale answer.
                self.invalidate_pending_physical_writes_reusing_changed(
                    view,
                    &mut read_physical_byte,
                    changed,
                );
            }
            // With no view, or a view that could not answer: the scan above may
            // already have consumed the barrier window, and asking that view
            // again would read a window that may be empty and leave the
            // baseline stale (#355).
            _ => {
                self.invalidate_pending_physical_writes_with(&mut read_physical_byte);
            }
        }
        super::execution::discard_executable_write_boundary_if_external();
        state
            .borrow_mut()
            .record_host_abi_boundary(token, first_new_entry);
    }

    fn flush_host_abi_transaction_with_bound(
        &self,
        token: HostMutationTransactionTokenV1,
        mem: &Rdram<'_>,
        write_bound: clean_handoff::HostWriteBound,
    ) {
        // `mem` is right here, exactly as in
        // `invalidate_pending_physical_writes` below.
        let view = fn64_runtime::RdramView::from_storage(mem.as_slice());
        self.flush_host_abi_transaction_inner(
            token,
            |physical| mem.load_bu(0xffff_ffff_8000_0000 | u64::from(physical)),
            Some(&view),
            write_bound,
        );
    }

    fn flush_host_abi_transaction(&self, token: HostMutationTransactionTokenV1, mem: &Rdram<'_>) {
        self.flush_host_abi_transaction_with_bound(
            token,
            mem,
            clean_handoff::HostWriteBound::Unknown,
        );
    }

    pub(super) fn finish_host_abi_transaction(
        &self,
        token: Option<HostMutationTransactionTokenV1>,
        mem: &Rdram<'_>,
    ) {
        let write_bound = clean_handoff::take_host_call_write_bound();
        let Some(token) = token else {
            return;
        };
        self.flush_host_abi_transaction_with_bound(token, mem, write_bound);
        self.mutation_state
            .as_ref()
            .expect("host transaction lost canonical mutation state")
            .borrow_mut()
            .finish_host_transaction(token);
    }

    /// Flush whatever host-ABI transaction `thread` has open, plus the RDRAM
    /// view when the caller has one. See
    /// [`Self::flush_host_abi_transaction_inner`] for why the view matters.
    pub(super) fn flush_active_host_abi_transaction_from_view(
        &self,
        thread: ThreadId,
        read_physical_byte: impl FnMut(u32) -> u8,
        view: Option<&fn64_runtime::RdramView<'_>>,
        write_bound: clean_handoff::HostWriteBound,
    ) {
        let token = self
            .mutation_state
            .as_ref()
            .and_then(|state| state.borrow().active_host_transaction(thread));
        if let Some(token) = token {
            self.flush_host_abi_transaction_inner(token, read_physical_byte, view, write_bound);
        }
    }

    pub(super) fn invalidate_pending_physical_writes(&self, mem: &Rdram<'_>) -> Vec<GenerationId> {
        // The twin of `reconcile_before_dispatch`: it runs at the SAME dispatch
        // boundaries and used to take the same per-byte snapshot -- a bounds
        // check and a lane XOR for each of 1,048,576 bytes. Fixing only the
        // reconcile side left half the cost in place.
        //
        // `mem` is right here, so read the snapshot word-wise and hand the
        // slower closure path only the callers that genuinely have nothing but
        // a byte reader.
        let view = fn64_runtime::RdramView::from_storage(mem.as_slice());
        self.invalidate_pending_physical_writes_from_view(&view, |physical| {
            mem.load_bu(0xffff_ffff_8000_0000 | u64::from(physical))
        })
    }

    /// Same contract as [`Self::invalidate_pending_physical_writes_with`], but
    /// snapshots word-wise from an RDRAM view.
    ///
    /// `seal_with` still needs a byte reader, so that stays a closure; only the
    /// per-dispatch 1 MiB snapshot moves to the view.
    pub(super) fn invalidate_pending_physical_writes_from_view(
        &self,
        view: &fn64_runtime::RdramView<'_>,
        read_physical_byte: impl FnMut(u32) -> u8,
    ) -> Vec<GenerationId> {
        self.invalidate_pending_physical_writes_inner(read_physical_byte, Some(view), None)
    }

    /// [`Self::invalidate_pending_physical_writes_from_view`] for a caller that
    /// has ALREADY scanned the watched region against this same view and is
    /// handing the answer down.
    ///
    /// Only for a caller whose list covers every byte written since its scan:
    /// `flush_host_abi_transaction_inner`, where nothing between the scan and
    /// this call writes guest memory (see the call site), and the child-writer
    /// commits in `execution.rs`. Any other caller must take the scanning form:
    /// a stale list here means the baseline advances over bytes that were never
    /// compared.
    ///
    /// It takes the list, not an `Option`: a scan that could not answer may
    /// already have consumed the barrier window, so the caller must take the
    /// copying form rather than let this view be asked a second time (#355).
    pub(super) fn invalidate_pending_physical_writes_reusing_changed(
        &self,
        view: &fn64_runtime::RdramView<'_>,
        read_physical_byte: impl FnMut(u32) -> u8,
        changed: Vec<(u32, u32)>,
    ) -> Vec<GenerationId> {
        self.invalidate_pending_physical_writes_inner(read_physical_byte, Some(view), Some(changed))
    }

    pub(super) fn invalidate_pending_physical_writes_with(
        &self,
        read_physical_byte: impl FnMut(u32) -> u8,
    ) -> Vec<GenerationId> {
        self.invalidate_pending_physical_writes_inner(read_physical_byte, None, None)
    }

    #[cfg(all(test, feature = "dynamic-mapped-runtime"))]
    #[inline]
    pub(super) fn has_pending_executable_writes(&self) -> bool {
        PENDING_EXECUTABLE_WRITES.with(|pending| !pending.borrow().is_empty())
            || PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| !pending.borrow().is_empty())
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[inline]
    pub(super) fn has_pending_attributed_executable_writes(&self) -> bool {
        PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| !pending.borrow().is_empty())
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[inline]
    pub(super) fn pending_executable_writes_len(&self) -> usize {
        PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow().len())
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[inline]
    pub(super) fn mutation_state_needs_seal(&self) -> bool {
        self.mutation_state
            .as_ref()
            .is_some_and(|state| !state.borrow().sealed)
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[inline]
    pub(super) fn assert_mutation_state_not_poisoned(&self) {
        if let Some(state) = &self.mutation_state {
            state.borrow().assert_not_poisoned();
        }
    }

    /// `reused_changed`, when `Some`, is the changed-range list the caller
    /// already computed against `view`. It replaces BOTH region scans this
    /// function would otherwise perform -- the `matches_view` short-circuit and
    /// the `changed_ranges_from_view` that follows a miss.
    fn invalidate_pending_physical_writes_inner(
        &self,
        mut read_physical_byte: impl FnMut(u32) -> u8,
        view: Option<&fn64_runtime::RdramView<'_>>,
        reused_changed: Option<Vec<(u32, u32)>>,
    ) -> Vec<GenerationId> {
        if self.install.overlays.is_some() {
            super::execution::discard_native_image_lookup_if_external();
        }
        // Close the barrier's recording window once per boundary:
        // - When `(Some(view), None)` and `mutation_state` is present,
        //   `changed_ranges_from_view` -> `guard::with_dirty_spans` performs
        //   the single consuming `disarm_and_capture()` below (calling it here
        //   too would tick `hot.note_boundary()` twice and duplicate promoted
        //   hot spans in `PENDING`).
        // - When `(Some(view), Some(changed))`, the caller already consumed
        //   this boundary's barrier window.
        // - Otherwise (no view or no mutation state), disarm explicitly here.
        if self.mutation_state.is_none() || view.is_none() {
            crate::write_barrier::guard::disarm_and_capture();
        }
        struct RecycledWriteQueues {
            writes: Vec<(u32, u32)>,
            events: Option<Vec<GuestWriteEvent>>,
        }
        impl Drop for RecycledWriteQueues {
            fn drop(&mut self) {
                let mut writes = std::mem::take(&mut self.writes);
                writes.clear();
                if writes.capacity() > 0 {
                    PENDING_EXECUTABLE_WRITES.with(|pending| {
                        let mut pending = pending.borrow_mut();
                        if pending.is_empty() && pending.capacity() < writes.capacity() {
                            *pending = writes;
                        } else {
                            SCRATCH_EXECUTABLE_WRITES.with(|scratch| {
                                let mut scratch = scratch.borrow_mut();
                                if scratch.capacity() < writes.capacity() {
                                    *scratch = writes;
                                }
                            });
                        }
                    });
                }
                if let Some(mut events) = self.events.take() {
                    events.clear();
                    if events.capacity() > 0 {
                        PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| {
                            let mut pending = pending.borrow_mut();
                            if pending.is_empty() && pending.capacity() < events.capacity() {
                                *pending = events;
                            } else {
                                SCRATCH_ATTRIBUTED_EXECUTABLE_WRITES.with(|scratch| {
                                    let mut scratch = scratch.borrow_mut();
                                    if scratch.capacity() < events.capacity() {
                                        *scratch = events;
                                    }
                                });
                            }
                        });
                    }
                }
            }
        }
        let writes = PENDING_EXECUTABLE_WRITES.with(|pending| {
            SCRATCH_EXECUTABLE_WRITES.with(|scratch| {
                let mut pending = pending.borrow_mut();
                let mut scratch = scratch.borrow_mut();
                scratch.clear();
                std::mem::swap(&mut *pending, &mut *scratch);
                std::mem::take(&mut *scratch)
            })
        });
        let events = PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| {
            SCRATCH_ATTRIBUTED_EXECUTABLE_WRITES.with(|scratch| {
                let mut pending = pending.borrow_mut();
                let mut scratch = scratch.borrow_mut();
                scratch.clear();
                std::mem::swap(&mut *pending, &mut *scratch);
                std::mem::take(&mut *scratch)
            })
        });
        let mut queues = RecycledWriteQueues {
            writes,
            events: Some(events),
        };
        let mut invalidated = Vec::new();
        if let Some(generations) = &self.generations {
            let mut generations = generations.borrow_mut();
            for &(physical_start, byte_len) in &queues.writes {
                let physical_end = physical_start.checked_add(byte_len).unwrap_or_else(|| {
                    recompiled_gap_panic(format!(
                        "canonical generation write range overflows: {physical_start:#010x} + {byte_len:#x}"
                    ))
                });
                if (self.install.overlays.as_ref())
                    .is_some_and(|overlays| !overlays.backs(physical_start, physical_end))
                {
                    continue;
                }
                invalidated.extend(
                    generations
                        .invalidate_physical_write(physical_start, physical_end)
                        .unwrap_or_else(|error| {
                            recompiled_gap_panic(format!(
                                "canonical generation write range is invalid: {error}"
                            ))
                        }),
                );
            }
            if !invalidated.is_empty() && self.install.overlays.is_some() {
                sync_active_native_image_ranges(&generations);
            }
        } else if self.mutation_state.is_none() {
            assert!(
                queues.writes.is_empty() && queues.events.as_ref().is_none_or(Vec::is_empty),
                "catalog without executable backing retained attributed writes"
            );
            return Vec::new();
        }
        invalidated.sort_unstable();
        invalidated.dedup();
        if let Some(state) = &self.mutation_state {
            state.borrow_mut().seal_with(&mut read_physical_byte);
            // Reading the snapshot copies EVERY watched byte out of RDRAM, and
            // the commit below then SHA-256s that copy. Both callers run this on
            // every dispatch, so when neither has anything pending the pair was
            // ~42% of the shell's profile against 1 sample of actual guest
            // execution.
            //
            // NOTE: gating this read on "does some queued write intersect a
            // watched range" is WRONG and was reverted. It assumes `writes`
            // enumerates every mutation of watched memory, and it does not --
            // at least one path reaches RDRAM without passing through
            // `record_executable_and_renderer_write`. Skipping the read on that
            // assumption leaves `expected` stale, and the next dispatch fails
            // as "unjournaled executable mutation changed physical RDRAM
            // [0x0009b0b3, 0x0009b0b4) before canonical static dispatch" --
            // the same byte as the original Blocker A panic, in the gate lane
            // at 200k steps. The unconditional read is what makes the snapshot
            // the source of truth rather than the write queue.
            // With nothing declared, this read exists only to discover an
            // UNDECLARED change -- the same assertion `reconcile_before_dispatch`
            // makes, and the one write attribution already covers. Measured
            // over WM2000's full route, 505,140 journal entries contained zero
            // changed ranges without a covering declaration.
            //
            // When writes or events ARE pending the read is mandatory: it is
            // what advances the baseline and journals the entry the receipts
            // bind to, so it runs regardless of this flag.
            // NOTE: this read is NOT skippable when the journal is off.
            //
            // It looks like a pure "did anything change undeclared" check, but
            // it also ADVANCES the baseline: `adopt_snapshot` accepts the
            // current bytes as `expected`. Skipping it leaves the baseline
            // stale, and a later dispatch re-detects a change that was already
            // accepted -- the exact failure 6a2c330 diagnosed, and it
            // reproduced here as
            // "unjournaled executable mutation changed physical RDRAM
            //  [0x0009b0b3, 0x0009b0b4)" at 3M steps under
            // FN64_FAST_MUTATION_JOURNAL=1.
            //
            // The reconcile check in `reconcile_before_dispatch` IS skippable,
            // because it only compares and never advances anything. That one
            // stays gated; this one does not.
            // Nothing to attribute AND the live bytes still equal the
            // baseline: `adopt_snapshot` below is then provably a no-op, since
            // its first act is to return early when `expected` already equals
            // the snapshot. Skipping the read is skipping a copy whose only
            // consumer would discard it.
            //
            // This is NOT the reverted write-queue gate. That one asked "does
            // some queued write intersect a watched range" and skipped on the
            // false premise that the queue enumerates every mutation -- so an
            // undeclared write left `expected` stale and resurfaced later as
            // the 0x0009b0b3 panic. This asks RDRAM ITSELF whether anything
            // changed, which is the same source of truth the unconditional
            // read consults. If any byte differs -- declared or not -- the
            // match fails and the full read, commit and baseline advance run
            // exactly as before. The snapshot stays the source of truth; only
            // the copy it would have produced is elided.
            // Decide the changed set ONCE against live RDRAM without building
            // the 1.44 MiB snapshot, and without consuming the mprotect write
            // barrier twice (a second barrier read after a `matches_view` miss
            // would see an already-reprotected empty window).
            //
            // `None` means unsealed or some watched byte lies outside storage,
            // falling through to the copying path which raises the owed panic.
            let changed = match (view, reused_changed) {
                (Some(view), Some(changed)) => {
                    debug_assert!(
                        state.borrow().sealed,
                        "reused changed-range list on an unsealed mutation state"
                    );
                    // Barrier-free full scan: calling `changed_ranges_from_view`
                    // here would consume the barrier window that the caller
                    // already drained and perturb hot-page counters in debug.
                    #[cfg(debug_assertions)]
                    debug_assert_eq!(
                        state.borrow().full_scan_changed_ranges(view).as_ref(),
                        Some(&changed),
                        "reused changed-range list disagrees with a fresh full scan: \
                         something wrote watched RDRAM between the caller's scan and here"
                    );
                    let _ = view;
                    Some(changed)
                }
                (Some(view), None) => state.borrow().changed_ranges_from_view(view),
                (None, _) => None,
            };
            if let (Some(view), Some(changed)) = (view, changed) {
                state.borrow().assert_not_poisoned();
                let events_empty = queues.events.as_ref().is_none_or(Vec::is_empty);
                if changed.is_empty() && events_empty && invalidated.is_empty() {
                    // Proven equal to the baseline with nothing to attribute
                    // (even if `queues.writes` recorded unwatched stack/heap
                    // stores), so `commit_from_view` would be a no-op and
                    // `arm`'s precondition holds.
                    self.arm_barrier_over_clean_region();
                    return invalidated;
                }
                if queues.writes.is_empty() && events_empty {
                    state.borrow_mut().adopt_from_view(view, changed);
                } else {
                    let events = queues.events.take().unwrap_or_default();
                    state
                        .borrow_mut()
                        .commit_from_view(view, changed, events, invalidated.clone());
                }
                // The baseline now equals live RDRAM over every watched byte:
                // bytes inside `changed` were just re-read into `expected`, and
                // bytes outside it were proven equal by the comparison that
                // produced `changed`. That is exactly `arm`'s precondition.
                self.arm_barrier_over_clean_region();
                return invalidated;
            }
            let snapshot = match view {
                Some(view) => state.borrow().read_snapshot_from_view(view),
                None => state.borrow().read_snapshot(read_physical_byte),
            };
            // Skip a commit that has nothing to say. Both the guest-execution
            // path and the device-time advance
            // (`process_live_executable_writes_from_host`) call this same
            // method on the same canonical state, and each drains
            // the shared PENDING_ATTRIBUTED_EXECUTABLE_WRITES queue.
            //
            // Whichever runs first consumes the declaration and refreshes
            // `watched[..].expected`. The second then arrives with an EMPTY
            // event list, and if it commits anyway it re-reads RDRAM, sees the
            // byte the first commit already accepted, and panics with
            // `events=0 declarations=0` -- which is exactly the WM2000 failure
            // at 0x8009b0b0.
            //
            // A commit with no writes and no events cannot establish anything,
            // so declining it is not a weakening: the first commit already
            // recorded the journal entry and advanced the baseline.
            let events_empty = queues.events.as_ref().is_none_or(Vec::is_empty);
            if queues.writes.is_empty() && events_empty {
                // Nothing to attribute, but the baseline still has to advance.
                //
                // Both the guest-execution path and the device-time advance
                // (`process_live_executable_writes_from_host`) call this on the
                // SAME canonical state, and each drains
                // the shared PENDING_ATTRIBUTED_EXECUTABLE_WRITES queue. The first
                // consumes the declaration and refreshes
                // `watched[..].expected`; the second arrives empty.
                //
                // Committing anyway made the second re-detect the byte the
                // first accepted (`events=0 declarations=0`). Skipping the
                // commit entirely just moved the same stale baseline to the
                // next `reconcile_snapshot_before_dispatch`, which reports it
                // as "before canonical static dispatch" -- measured, not
                // assumed. Adopting the snapshot without journalling an empty
                // batch is what actually keeps the two callers consistent.
                state.borrow_mut().adopt_snapshot(snapshot);
            } else {
                let events = queues.events.take().unwrap_or_default();
                state
                    .borrow_mut()
                    .commit_snapshot(snapshot, events, invalidated.clone());
            }
            // Both snapshot forms replace `expected` wholesale with the bytes
            // just read from live RDRAM, so the baseline again equals the
            // region and the barrier's precondition holds.
            self.arm_barrier_over_clean_region();
        }
        invalidated
    }

    /// Re-protect the watched region, having just made the baseline match it.
    ///
    /// The ONLY caller of `arm` in the crate, so the precondition -- the
    /// watched region equals the sealed baseline -- has one place to be
    /// checked rather than being restated at each boundary. Every path that
    /// reaches here has either proven equality by comparison or established it
    /// by writing the baseline from the live bytes.
    ///
    /// Binding happens here too rather than at boot: the watched ranges are not
    /// known until the mutation state is sealed, and `bind` is idempotent.
    fn arm_barrier_over_clean_region(&self) {
        if !crate::write_barrier::requested() {
            return;
        }
        let Some(state) = self.mutation_state.as_ref() else {
            return;
        };
        let state = state.borrow();
        if !state.sealed {
            return;
        }
        let (base, len) = crate::host::registered_process_rdram();
        if base.is_null() {
            return;
        }
        crate::write_barrier::guard::bind_shared(base, len, &state.watched_ranges);
        crate::write_barrier::guard::arm_after_proven_clean();
    }

    pub(super) fn mutation_evidence_snapshot(
        &self,
    ) -> Option<CanonicalExecutableMutationJournalEvidenceV1> {
        self.mutation_state.as_ref().and_then(|state| {
            let state = state.borrow();
            (!state.evidence_omitted).then(|| state.evidence_snapshot())
        })
    }

    pub(super) fn generation_evidence_snapshot(&self) -> Option<BackedGenerationCatalogEvidenceV1> {
        self.generations
            .as_ref()
            .map(|generations| generations.borrow().evidence_snapshot())
    }

    /// Whether `[physical_start, physical_end)` intersects the physical backing
    /// of any generation that is CURRENTLY RESIDENT.
    ///
    /// This is the same scan `invalidate_physical_write` performs
    /// (`fn64-cpu-runtime` `generation/mod.rs:1292`): for each active segment,
    /// test the owning generation's backing spans for intersection. `active`
    /// holds segments rather than generations, so this is a handful of interval
    /// tests per store.
    ///
    /// `None` means the question cannot be answered right now -- there is no
    /// generation catalog, or the catalog is already mutably borrowed by the
    /// runner. Callers must treat `None` as "assume resident": this runs on the
    /// guest store path, where a borrow panic would be a hard crash and a
    /// permissive answer would let stale translated code execute.
    pub(super) fn resident_backing_intersects(
        &self,
        physical_start: u32,
        physical_end: u32,
    ) -> Option<bool> {
        let generations = self.generations.as_ref()?;
        // `try_borrow`, never `borrow`. Every catalog mutation happens in the
        // runner between dispatches rather than under translated code, so this
        // is not expected to contend -- but "not expected" is not a safety
        // argument for a panic on the hot store path.
        let catalog = generations.try_borrow().ok()?;
        Some(resident_backing_intersects_catalog(
            &catalog,
            physical_start,
            physical_end,
        ))
    }
}

/// The resident-backing scan itself, over a borrowed catalog.
///
/// This mirrors `invalidate_physical_write` (`fn64-cpu-runtime`
/// `generation/mod.rs`): for each ACTIVE generation, test that generation's
/// DIGESTED IMAGE for intersection. `active` holds segments rather than
/// generations, and a generation's backing is typically one or two spans, so
/// this is a handful of interval tests per store.
///
/// The two predicates are a matched pair and must be narrowed together. They
/// share `digested_image_intersects` precisely so the mirror cannot drift:
/// retirement decides whether the translation survives the write, and this
/// decides whether the write ends the block. If this one stayed wide while
/// retirement narrowed, generations would remain resident and this would
/// answer "resident" far more often -- measured as 2.48x more scheduler steps
/// for byte-identical guest work.
pub(super) fn resident_backing_intersects_catalog(
    catalog: &BackedPrecompiledGenerationCatalogV1,
    physical_start: u32,
    physical_end: u32,
) -> bool {
    catalog.any_active_digested_image_intersects(physical_start, physical_end)
}

#[cfg(test)]
mod mutation_journal_mode_tests {
    use super::MutationJournalMode;

    #[test]
    fn mutation_journal_mode_resolve_honors_defaults_and_overrides() {
        assert_eq!(
            MutationJournalMode::resolve(None, MutationJournalMode::FastAttribution),
            MutationJournalMode::FastAttribution
        );
        for off in ["", "0", "false", "FALSE", "no", "off", "  "] {
            assert_eq!(
                MutationJournalMode::resolve(Some(off), MutationJournalMode::FastAttribution),
                MutationJournalMode::ContinuousSnapshot
            );
        }
        for on in ["1", "true", "TRUE", "Yes", "on", " 1 "] {
            assert_eq!(
                MutationJournalMode::resolve(Some(on), MutationJournalMode::ContinuousSnapshot),
                MutationJournalMode::FastAttribution
            );
        }
        assert_eq!(
            MutationJournalMode::resolve(None, MutationJournalMode::ContinuousSnapshot),
            MutationJournalMode::ContinuousSnapshot
        );
    }
}
