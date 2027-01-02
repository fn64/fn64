use super::*;

pub(super) fn select_clock(revision: fn64_runtime::TimingRevision) {
    use fn64_cpu_runtime::cpi::{set_issue_timing, TransferPolicy};
    set_issue_timing(match revision {
        fn64_runtime::TimingRevision::Block => None,
        fn64_runtime::TimingRevision::Issue => Some(TransferPolicy::Carry),
    });
}

/// Start a new run of the CPU with the caches of `model`, cold, and the clock
/// it needs.
fn select_caches(model: fn64_runtime::CacheModel) {
    select_clock(model.timing_revision());
    fn64_cpu_runtime::primary_cache::select_exact(model == fn64_runtime::CacheModel::Exact);
}

pub(crate) fn selected_clock() -> fn64_runtime::TimingRevision {
    if fn64_cpu_runtime::cpi::issue_timing() {
        fn64_runtime::TimingRevision::Issue
    } else {
        fn64_runtime::TimingRevision::Block
    }
}

/// Return the static link-time vram for a callback pointer relocated into a
/// currently loaded overlay, if any.
pub fn canonical_vram(vram: u32) -> Option<u32> {
    with_host(|host| host.sections.canonical_vram(vram))
}

/// Install the generated module's dispatcher for both thread 0 and every
/// OSThread subsequently created by `osCreateThread`.
pub fn set_entry_lookup(lookup: Lookup, rdram_len: usize) {
    set_entry_lookup_config(lookup, rdram_len, None);
}

/// Install a function-lane dispatcher and bind the stable identity of its
/// generated native artifact for release evidence.
///
/// The identity must come from the artifact producer (normally its SHA-256),
/// not from section geometry or native callable addresses. Reinstalling via
/// [`set_entry_lookup`] deliberately clears it.
pub fn set_entry_lookup_with_artifact_identity(
    lookup: Lookup,
    rdram_len: usize,
    identity: ProgramArtifactIdentity,
) {
    set_entry_lookup_config(lookup, rdram_len, Some(identity));
}

/// Install a function-lane dispatcher whose generated artifact exports the
/// current whole-function entry-observation schema.
///
/// `schema` must be the `FN64_FUNCTION_ENTRY_OBSERVATION_SCHEMA` constant from
/// the same generated artifact identified by `identity`. Keeping this separate
/// from [`set_entry_lookup_with_artifact_identity`] makes stale or handwritten
/// callable sets non-authoritative instead of silently producing a partial
/// destination history.
pub fn set_entry_lookup_with_execution_observation(
    lookup: Lookup,
    rdram_len: usize,
    identity: ProgramArtifactIdentity,
    schema: FunctionEntryObservationSchema,
) {
    set_entry_lookup_config(lookup, rdram_len, Some(identity));
    FUNCTION_LANE_ENTRY_OBSERVATION_SCHEMA.with(|installed| installed.set(Some(schema)));
    fn64_cpu_runtime::set_function_entry_observer(Some(observe_function_entry));
}

fn set_entry_lookup_config(
    lookup: Lookup,
    rdram_len: usize,
    identity: Option<ProgramArtifactIdentity>,
) {
    select_caches(fn64_runtime::CacheModel::Coherent);
    assert!(rdram_len > 0, "recompiled RDRAM length must be nonzero");
    clean_handoff::clear_all();
    #[cfg(feature = "dynamic-mapped-runtime")]
    super::dynamic_bindings::reset_dirty_line_tracker(false);
    PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    CPU_INSTRUCTION_STORE_TRACE.with(|trace| *trace.borrow_mut() = None);
    RDP_RENDERER_WRITER_TRACE.with(|trace| *trace.borrow_mut() = None);
    clear_executable_write_ranges();
    FUNCTION_EXECUTION_DESTINATIONS.with(|destinations| destinations.borrow_mut().clear());
    FUNCTION_LANE_ARTIFACT_IDENTITY.with(|installed| installed.set(identity));
    FUNCTION_LANE_ENTRY_OBSERVATION_SCHEMA.with(|installed| installed.set(None));
    fn64_cpu_runtime::set_function_entry_observer(None);
    fn64_cpu_runtime::set_write_observer(Some(observe_renderer_write));
    fn64_cpu_runtime::set_guest_write_boundary_observer(None);
    fn64_cpu_runtime::set_unsupported_observer(Some(record_recompiled_unsupported));
    with_host(|host| {
        host.recompiled_lookup = Some(lookup);
        host.recompiled_program = None;
        host.canonical_recompiled_program = None;
        host.recompiled_rdram_len = rdram_len;
    });
}

pub(super) fn set_block_program(program: LiveBlockProgram, rdram_len: usize) {
    select_caches(fn64_runtime::CacheModel::Coherent);
    assert!(rdram_len > 0, "recompiled RDRAM length must be nonzero");
    clean_handoff::clear_all();
    #[cfg(feature = "dynamic-mapped-runtime")]
    super::dynamic_bindings::reset_dirty_line_tracker(false);
    PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    RDP_RENDERER_WRITER_TRACE.with(|trace| *trace.borrow_mut() = None);
    clear_executable_write_ranges();
    FUNCTION_EXECUTION_DESTINATIONS.with(|destinations| destinations.borrow_mut().clear());
    BLOCK_HOST_BOUNDARIES.with(|boundaries| boundaries.borrow_mut().clear());
    BLOCK_HOST_BOUNDARY_HISTORY_LIMIT.with(|limit| limit.set(None));
    BLOCK_HOST_BOUNDARY_HISTORY_ENABLED.with(|enabled| enabled.set(true));
    EXECUTABLE_MUTATION_JOURNAL_EVIDENCE_ENABLED.with(|enabled| enabled.set(true));
    FUNCTION_LANE_ARTIFACT_IDENTITY.with(|installed| installed.set(None));
    FUNCTION_LANE_ENTRY_OBSERVATION_SCHEMA.with(|installed| installed.set(None));
    fn64_cpu_runtime::set_function_entry_observer(None);
    fn64_cpu_runtime::set_unsupported_observer(Some(record_recompiled_unsupported));
    fn64_cpu_runtime::set_guest_write_boundary_observer(Some(classify_live_executable_write));
    with_host(|host| {
        host.recompiled_lookup = None;
        host.recompiled_program = Some(program);
        host.canonical_recompiled_program = None;
        host.recompiled_rdram_len = rdram_len;
    });
}

pub(super) fn set_catalog_block_program(
    install: CatalogResolverInstallV1,
    rdram_len: usize,
) -> CanonicalLiveBlockProgramV1 {
    set_catalog_program_parts(
        install,
        None,
        fn64_runtime::CacheModel::Coherent,
        rdram_len,
        None,
    )
}

pub(super) fn set_catalog_generation_program(
    install: CatalogGenerationInstallV1,
    rdram_len: usize,
) -> CanonicalLiveBlockProgramV1 {
    set_catalog_program_parts(
        install.resolver,
        Some(install.generations),
        install.caches,
        rdram_len,
        None,
    )
}

fn set_catalog_program_parts(
    install: CatalogResolverInstallV1,
    generations: Option<BackedPrecompiledGenerationCatalogV1>,
    caches: fn64_runtime::CacheModel,
    rdram_len: usize,
    bootstrap: Option<&ValidatedBootstrapRdramV1>,
) -> CanonicalLiveBlockProgramV1 {
    if caches == fn64_runtime::CacheModel::Exact {
        assert!(
            cfg!(feature = "dynamic-mapped-runtime"),
            "exact caches need the stepper of the dynamic runtime"
        );
        // Neither one goes through the caches.
        assert!(
            install.overlays.is_none() && install.host_functions.is_empty(),
            "exact caches run no compiled overlay and no host function"
        );
    }
    select_caches(caches);
    assert!(rdram_len > 0, "recompiled RDRAM length must be nonzero");
    let ranges = executable_physical_ranges_for_parts(&install, generations.as_ref());
    let watched_ranges = ranges
        .iter()
        .map(
            |&(physical_start, physical_end)| PendingExecutableWriteEvidenceSnapshot {
                physical_start,
                physical_end,
            },
        )
        .collect::<Vec<_>>();
    let writer_program_model_sha256 =
        canonical_writer_program_model_sha256(&install, generations.as_ref(), &watched_ranges);
    if let Some(&(_, required_end)) = ranges.last() {
        assert!(
            usize::try_from(required_end).unwrap() <= rdram_len,
            "canonical executable backing ends at physical RDRAM {required_end:#010x}, beyond the installed {rdram_len:#x}-byte allocation"
        );
    }
    PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    clean_handoff::clear_all();
    #[cfg(feature = "dynamic-mapped-runtime")]
    super::dynamic_bindings::reset_dirty_line_tracker(false);
    RDP_RENDERER_WRITER_TRACE.with(|trace| *trace.borrow_mut() = None);
    clear_executable_write_ranges();
    FUNCTION_EXECUTION_DESTINATIONS.with(|destinations| destinations.borrow_mut().clear());
    BLOCK_HOST_BOUNDARIES.with(|boundaries| boundaries.borrow_mut().clear());
    BLOCK_HOST_BOUNDARY_HISTORY_LIMIT.with(|limit| limit.set(None));
    BLOCK_HOST_BOUNDARY_HISTORY_ENABLED.with(|enabled| enabled.set(true));
    EXECUTABLE_MUTATION_JOURNAL_EVIDENCE_ENABLED.with(|enabled| enabled.set(true));
    FUNCTION_LANE_ARTIFACT_IDENTITY.with(|installed| installed.set(None));
    FUNCTION_LANE_ENTRY_OBSERVATION_SCHEMA.with(|installed| installed.set(None));
    fn64_cpu_runtime::set_function_entry_observer(None);
    fn64_cpu_runtime::set_unsupported_observer(Some(record_recompiled_unsupported));
    fn64_cpu_runtime::set_host_lookup(None);
    let mutation_state = (!ranges.is_empty()).then(|| {
        let had_bootstrap = bootstrap.is_some();
        let state = bootstrap.map_or_else(
            || CanonicalExecutableMutationStateV1::new(&ranges),
            |validated| {
                CanonicalExecutableMutationStateV1::from_bootstrap(
                    validated.receipt.evidence(),
                    &validated.storage,
                )
            },
        );
        // Which branch seeded the baseline, and what it holds for the byte
        // that has blocked every deep run. `new()` leaves `expected` empty and
        // relies on a later `seal_with` over live memory; `from_bootstrap`
        // seals zeros and commits the published bytes over them. Only one of
        // those can leave a zero baseline for published ROM.
        if crate::diag_env::diag_env_present("FN64_BASELINE_PROBE") {
            let byte = state.expected_byte_at(0x0009_b0b3);
            eprintln!("[baseline] from_bootstrap={had_bootstrap} expected[0x0009b0b3]={byte:?}");
        }
        Rc::new(RefCell::new(state))
    });
    let generations = generations.map(|generations| Rc::new(RefCell::new(generations)));
    if let Some(state) = mutation_state.as_ref() {
        // Install the ranges the GUARD watches, not the ones passed in.
        //
        // `record_executable_and_renderer_write` decides whether a guest write
        // is an attributed executable write by intersecting it with
        // EXECUTABLE_WRITE_RANGES, while `commit_snapshot` later panics based
        // on `mutation_state`'s watched set. Those are the same list only on
        // the `new(&ranges)` path. `from_bootstrap` derives its watched ranges
        // from the bootstrap receipt's own `watched_ranges` instead, so on
        // that path -- which is the one WM2000 takes -- a store landing in the
        // guard's set but outside `ranges` was never recorded as attributed.
        //
        // That is exactly the observed failure: a guest CPU store zeroes the
        // instruction word at 0x8009b0b0, `notify_cpu_instruction_store` fires,
        // and the commit boundary still reports `events=0 declarations=0`
        // because the observer had filtered it out.
        EXECUTABLE_WRITE_RANGES.with(|installed| {
            let mut installed = installed.borrow_mut();
            installed.extend(state.borrow().watched_ranges_slice().iter().copied());
        });
        let watched_covers_generations = {
            let watched = state.borrow();
            let watched_slice = watched.watched_ranges_slice();
            ranges.iter().all(|&(start, end)| {
                watched_slice
                    .iter()
                    .any(|&(ws, we)| ws <= start && end <= we)
            })
        };
        if install.overlays.is_some() {
            if let Some(generations) = generations.as_ref() {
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
            fn64_cpu_runtime::set_guest_write_boundary_observer(Some(
                classify_live_write_beside_native_images,
            ));
            sync_guest_write_boundary_ranges(true);
        } else {
            fn64_cpu_runtime::set_guest_write_boundary_observer(Some(
                classify_live_executable_write,
            ));
            sync_guest_write_boundary_ranges(true);
        }
        fn64_cpu_runtime::set_write_observer(Some(if install.overlays.is_some() {
            record_canonical_overlay_and_renderer_write
        } else if watched_covers_generations {
            record_canonical_executable_and_renderer_write
        } else {
            record_executable_and_renderer_write
        }));
    } else {
        fn64_cpu_runtime::set_guest_write_boundary_observer(None);
        fn64_cpu_runtime::set_write_observer(Some(observe_renderer_write));
    }
    let live = CanonicalLiveBlockProgramV1 {
        install: Rc::new(install),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_units: Rc::new(RefCell::new(None)),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_host_bindings: Rc::new(RefCell::new(None)),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_withheld_static_key: Rc::new(Cell::new(None)),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_execution_aggregates: Rc::new(RefCell::new(DynamicExecutionAggregatesV1::default())),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_dropped_identity_activations: Rc::new(Cell::new(0)),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_dropped_identity_charged_instructions: Rc::new(Cell::new(0)),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_dropped_identity_unsupported_exits: Rc::new(Cell::new(0)),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_dropped_attempted_entry_activations: Rc::new(Cell::new(0)),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_dropped_attempted_entry_charged_instructions: Rc::new(Cell::new(0)),
        #[cfg(feature = "dynamic-mapped-runtime")]
        dynamic_dropped_attempted_entry_unsupported_exits: Rc::new(Cell::new(0)),
        canonical_charged_instructions: Rc::new(Cell::new(0)),
        canonical_instruction_limit: Rc::new(Cell::new(None)),
        thread_publications: Rc::new(RefCell::new(BTreeMap::new())),
        generations,
        mutation_state,
        bootstrap_evidence: bootstrap.map(|validated| validated.receipt.evidence().clone()),
        writer_program_model_sha256,
        bootstrap_writer_completion: Rc::new(RefCell::new(None)),
        cpu_writer_runtime_state_taken: Rc::new(Cell::new(false)),
        cpu_writer_trace_epoch_id: Rc::new(Cell::new(None)),
        pi_writer_runtime_state_taken: Rc::new(Cell::new(false)),
        pi_writer_trace_epoch_id: Rc::new(Cell::new(None)),
        si_writer_runtime_state_taken: Rc::new(Cell::new(false)),
        sp_writer_runtime_state_taken: Rc::new(Cell::new(false)),
        sp_writer_trace_epoch_id: Rc::new(Cell::new(None)),
        host_abi_writer_runtime_state_taken: Rc::new(Cell::new(false)),
        rsp_writer_runtime_state_taken: Rc::new(Cell::new(false)),
        rsp_writer_trace_epoch_id: Rc::new(Cell::new(None)),
        rdp_renderer_writer_runtime_state_taken: Rc::new(Cell::new(false)),
        rdp_renderer_writer_trace_epoch_id: Rc::new(Cell::new(None)),
    };
    with_host(|host| {
        host.recompiled_lookup = None;
        host.recompiled_program = None;
        host.canonical_recompiled_program = Some(live.clone());
        host.recompiled_rdram_len = rdram_len;
    });
    live
}

/// Install the closed, immutable AOT generation inventory used by fetch-time
/// digest selection. Every referenced shard must already be registered in the
/// live `BlockProgram`; activation changes only virtual interval ownership and
/// never invokes a builder, interpreter, or runtime translator.
pub fn install_precompiled_generation_catalog(catalog: PrecompiledGenerationCatalog) {
    let live = with_host(|host| host.recompiled_program.clone()).unwrap_or_else(|| {
        panic!("install_precompiled_generation_catalog: no live BlockProgram is installed")
    });
    catalog
        .validate_program(&live.program.borrow())
        .unwrap_or_else(|error| {
            panic!("install_precompiled_generation_catalog: catalog does not match the live BlockProgram: {error}")
        });
    let mut installed = live.precompiled_generations.borrow_mut();
    assert!(
        installed.is_none(),
        "precompiled generation catalog is already installed"
    );
    *installed = Some(catalog);
}

/// Replace one live executable region with a new immutable bank generation.
/// This is safe at host/device boundaries, where `run_block_program` has
/// already dropped its immutable dispatch borrow. The old bank and runner are
/// retired atomically by [`ExecutableRegion::install`].
pub fn install_live_block_generation(
    region: &mut ExecutableRegion,
    code: CodeBank,
    runner: GeneratedBankRunner,
) -> Result<Option<BankId>, GenerationError> {
    let live = with_host(|host| host.recompiled_program.clone()).unwrap_or_else(|| {
        panic!("install_live_block_generation: no live BlockProgram is installed")
    });
    let result = region.install(&mut live.program.borrow_mut(), code, runner);
    result
}

/// Observe one physical RDRAM span as the backing bytes for an already-live
/// virtual executable region. CPU stores and device DMA writes that intersect
/// the physical span rebuild and atomically replace its active immutable bank
/// at the next host boundary.
///
/// The builder is deliberately a pure function of the final committed byte
/// image and a monotonically increasing generation number. It may select a
/// pre-generated runner today or invoke a future translator, but may not
/// publish half of a code/runner pair.
pub fn register_live_executable_region(
    physical_start: u32,
    physical_end: u32,
    region: ExecutableRegion,
    builder: LiveGenerationBuilder,
) {
    register_live_executable_region_config(
        physical_start,
        physical_end,
        region,
        builder,
        None,
        ExecutableActivation::EagerPublication,
    );
}

/// Observe a replaceable executable image whose writer may construct it over
/// many guest instructions. Writes mark it dirty, but generation lookup is
/// deferred until an attempted fetch reports the completed live digest.
pub fn register_fetch_activated_executable_region(
    physical_start: u32,
    physical_end: u32,
    region: ExecutableRegion,
    builder: LiveGenerationBuilder,
) {
    register_live_executable_region_config(
        physical_start,
        physical_end,
        region,
        builder,
        None,
        ExecutableActivation::FetchBoundary,
    );
}

/// Register a dynamic executable region while binding the stable artifact
/// which implements its pure generation builder.
pub fn register_live_executable_region_with_artifact_identity(
    physical_start: u32,
    physical_end: u32,
    region: ExecutableRegion,
    builder: LiveGenerationBuilder,
    builder_artifact_identity: ProgramArtifactIdentity,
) {
    register_live_executable_region_config(
        physical_start,
        physical_end,
        region,
        builder,
        Some(builder_artifact_identity),
        ExecutableActivation::EagerPublication,
    );
}

/// Register a fetch-activated executable image while binding the stable
/// artifact which performs its closed-set generation selection.
pub fn register_fetch_activated_executable_region_with_artifact_identity(
    physical_start: u32,
    physical_end: u32,
    region: ExecutableRegion,
    builder: LiveGenerationBuilder,
    builder_artifact_identity: ProgramArtifactIdentity,
) {
    register_live_executable_region_config(
        physical_start,
        physical_end,
        region,
        builder,
        Some(builder_artifact_identity),
        ExecutableActivation::FetchBoundary,
    );
}

fn register_live_executable_region_config(
    physical_start: u32,
    physical_end: u32,
    region: ExecutableRegion,
    builder: LiveGenerationBuilder,
    builder_artifact_identity: Option<ProgramArtifactIdentity>,
    activation: ExecutableActivation,
) {
    assert!(
        physical_start < physical_end,
        "observed executable RDRAM region must be nonempty"
    );
    assert!(
        physical_start.is_multiple_of(4) && physical_end.is_multiple_of(4),
        "observed executable RDRAM bounds must be instruction-aligned"
    );
    let physical_len = physical_end - physical_start;
    let virtual_len = region.end().get() - region.start().get();
    assert_eq!(
        physical_len, virtual_len,
        "observed physical and virtual executable regions must have equal byte lengths"
    );
    let active = region.active_bank().unwrap_or_else(|| {
        panic!("observed executable region must have an installed active generation")
    });
    let (live, rdram_len) = with_host(|host| {
        (
            host.recompiled_program.clone().unwrap_or_else(|| {
                panic!("register_live_executable_region: no live BlockProgram is installed")
            }),
            host.recompiled_rdram_len,
        )
    });
    assert!(
        usize::try_from(physical_end).expect("physical executable end exceeds usize") <= rdram_len,
        "observed executable RDRAM end {physical_end:#010x} exceeds allocation {rdram_len:#x}"
    );
    {
        let program = live.program.borrow();
        let code = program.code().bank(active).unwrap_or_else(|| {
            panic!("observed executable region references missing active generation {active}")
        });
        assert_eq!(
            (code.vram_start(), code.vram_end()),
            (region.start(), region.end()),
            "observed executable region does not match its active bank"
        );
    }
    let mut regions = live.executable_regions.borrow_mut();
    assert!(
        regions.iter().all(|existing| {
            physical_end <= existing.physical_start || physical_start >= existing.physical_end
        }),
        "observed executable physical region overlaps an existing registration"
    );
    assert!(
        regions.iter().all(|existing| {
            region.end() <= existing.region.start() || region.start() >= existing.region.end()
        }),
        "observed executable virtual region overlaps an existing registration"
    );
    regions.push(ObservedExecutableRegion {
        physical_start,
        physical_end,
        region,
        next_generation: 1,
        builder,
        builder_artifact_identity,
        activation,
    });
    EXECUTABLE_WRITE_RANGES.with(|ranges| {
        ranges.borrow_mut().extend([(physical_start, physical_end)]);
    });
}

thread_local! {
    static TRANSLATED_DISPATCH_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// RAII scope marking active translated guest execution (static AOT dispatch or
/// dynamic mapped block execution) on the current thread.
///
/// Exact interleaving closed: active generation A executes raw `SP_STATUS` MMIO
/// -> `dispatch_lle::run_segment` -> RSP DMA overwrites A's executable backing ->
/// `notify_rsp_execution_or_hle_writeback` requests `ExecutableWrite` ->
/// `CatalogNestedWriterTransactionV1::commit` retires A -> previously discarded
/// the pending `ExecutableWrite` request while runner A was still on the stack,
/// letting runner A continue locally or follow a direct `Transfer` under retired
/// generation A. Preserving the boundary while `TRANSLATED_DISPATCH_DEPTH > 0`
/// forces runner A to exit at its next instruction boundary, and dropping the
/// outermost guard clears any unconsumed bit before the next dispatch.
pub(super) struct TranslatedDispatchGuard {
    _private: (),
}

impl TranslatedDispatchGuard {
    pub(super) fn enter() -> Self {
        TRANSLATED_DISPATCH_DEPTH.with(|depth| {
            depth.set(
                depth
                    .get()
                    .checked_add(1)
                    .expect("translated dispatch depth overflow"),
            );
        });
        Self { _private: () }
    }
}

impl Drop for TranslatedDispatchGuard {
    fn drop(&mut self) {
        TRANSLATED_DISPATCH_DEPTH.with(|depth| {
            let Some(next) = depth.get().checked_sub(1) else {
                if !std::thread::panicking() {
                    panic!("translated dispatch depth underflow");
                }
                return;
            };
            depth.set(next);
            if next == 0 {
                fn64_cpu_runtime::discard_executable_write_boundary();
            }
        });
    }
}

pub(super) fn in_translated_dispatch() -> bool {
    TRANSLATED_DISPATCH_DEPTH.with(|depth| depth.get() > 0)
}

pub(super) fn discard_executable_write_boundary_if_external() {
    if !in_translated_dispatch() {
        fn64_cpu_runtime::discard_executable_write_boundary();
    }
}

/// A nested commit applies the write but cannot redirect the runner under it, so
/// the request must outlive the commit. The dispatcher consumes it at the end of
/// the turn, or the commit that follows every slice of translated code does.
pub(super) fn discard_native_image_lookup_if_external() {
    if !in_translated_dispatch() {
        fn64_cpu_runtime::take_native_image_lookup();
    }
}

/// Apply DMA-originated executable writes after the device fabric has
/// committed all bytes, but before it publishes completion messages or any
/// guest coroutine can resume.
///
/// Wrapped for `FN64_EXECUTOR_SPLIT` on the same reasoning as
/// `checkpoint_catalog_host_transaction_before_suspend` above.
pub(crate) fn process_live_executable_writes_from_host() {
    match crate::task_dispatch::executor_split_enabled().then(std::time::Instant::now) {
        Some(at) => {
            process_live_executable_writes_from_host_inner();
            crate::task_dispatch::note_executor_split(
                &crate::task_dispatch::EXEC_GUARD_DEVICE_NS,
                Some(&crate::task_dispatch::EXEC_GUARD_DEVICE_CALLS),
                at.elapsed().as_nanos() as u64,
            );
        }
        None => process_live_executable_writes_from_host_inner(),
    }
}

fn process_live_executable_writes_from_host_inner() {
    let (catalog, live) = with_host(|host| {
        (
            host.canonical_recompiled_program.clone(),
            host.recompiled_program.clone(),
        )
    });
    if let Some(catalog) = catalog {
        let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
        let required_end = catalog
            .mutation_state
            .as_ref()
            .map(|state| state.borrow().required_physical_end() as usize)
            .unwrap_or(1);
        assert!(
            !rdram.is_null() && rdram_len >= required_end,
            "canonical generation host write RDRAM allocation {rdram_len:#x} does not cover watched physical end {required_end:#x}"
        );
        // SAFETY: device/host publication runs only while guest execution is
        // suspended; the registered process allocation remains live.
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
        // Hand the view in as well as the byte reader.
        //
        // `invalidate_pending_physical_writes_inner` has two ways to learn
        // what changed. With a view it runs `changed_ranges_from_view` -- one
        // `memcmp` per watched range, then a copy of only the bytes that
        // differ. Without one it falls back to `read_snapshot`, which
        // materializes the whole watched region through a per-byte closure:
        // on WM2000 that is the 1 MiB boot bank rebuilt byte by byte at every
        // device-time advance. Profiling put this call at 6.2% of self time
        // and its sibling at `commit_with` at 9.3%, essentially all of it
        // inside that per-byte `collect`.
        //
        // The `assert!` above already proves the allocation covers every
        // watched byte, which is the same fact `RdramPtr` reads on faith, so
        // the slice carries no obligation the pointer did not already carry.
        //
        // SAFETY: as for `storage` above -- guest execution is suspended for
        // the duration of this call and the process allocation outlives it.
        // `rdram_len` is the registered length of that one allocation.
        let rdram_guard = unsafe { crate::rdram_view::ProcessRdram::new(rdram, rdram_len) };
        let view = rdram_guard.view();
        catalog.invalidate_pending_physical_writes_from_view(&view, |physical| unsafe {
            storage.read_u8(fn64_runtime::RdramAddr::from_offset(physical))
        });
        discard_executable_write_boundary_if_external();
        return;
    }
    let Some(live) = live else {
        PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
        PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
        discard_executable_write_boundary_if_external();
        return;
    };
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    assert!(
        !rdram.is_null() && rdram_len > 0,
        "live BlockProgram has no process RDRAM allocation"
    );
    // SAFETY: block execution is suspended at this device boundary and the
    // boot contract keeps the one process RDRAM allocation live throughout.
    // Use the raw storage adapter instead of manufacturing a second `&mut`
    // slice while the dormant coroutine retains its checked `Rdram` view.
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    process_executable_writes(&live, |offset| unsafe {
        storage.read_u8(fn64_runtime::RdramAddr::from_offset(offset))
    });
    discard_executable_write_boundary_if_external();
}

/// Commit the active catalog host transaction's current mutation prefix before
/// its coroutine yields control. This closes the exact interleaving
/// `HostAbi write -> coroutine suspend -> device/other-thread same-byte write
/// -> HostAbi resume`: the parent prefix advances the canonical baseline before
/// any child or different guest coroutine can run.
///
/// Wrapped for `FN64_EXECUTOR_SPLIT` rather than timed at its two call sites
/// in `suspend_active_coroutine`: a wrapper cannot drift out of sync with the
/// call sites, and a third caller added later is timed automatically.
pub(crate) fn checkpoint_catalog_host_transaction_before_suspend_with_bound(
    write_bound: clean_handoff::HostWriteBound,
) -> bool {
    match crate::task_dispatch::executor_split_enabled().then(std::time::Instant::now) {
        Some(at) => {
            let flushed = checkpoint_catalog_host_transaction_before_suspend_inner(write_bound);
            crate::task_dispatch::note_executor_split(
                &crate::task_dispatch::EXEC_GUARD_SUSPEND_NS,
                Some(&crate::task_dispatch::EXEC_GUARD_SUSPEND_CALLS),
                at.elapsed().as_nanos() as u64,
            );
            flushed
        }
        None => checkpoint_catalog_host_transaction_before_suspend_inner(write_bound),
    }
}

fn checkpoint_catalog_host_transaction_before_suspend_inner(
    write_bound: clean_handoff::HostWriteBound,
) -> bool {
    let Some(thread) = crate::ACTIVE_THREAD_ID.with(Cell::get) else {
        return false;
    };
    let (live, rdram, rdram_len) = with_host(|host| {
        (
            host.canonical_recompiled_program.clone(),
            host.runtime_rdram,
            host.runtime_rdram_len,
        )
    });
    let Some(live) = live else {
        return false;
    };
    let Some(required_end) = live.mutation_state.as_ref().and_then(|state| {
        let state = state.borrow();
        state
            .active_host_transaction(thread)
            .map(|_| state.required_physical_end() as usize)
    }) else {
        return false;
    };
    assert!(
        !rdram.is_null() && rdram_len >= required_end,
        "catalog host transaction checkpoint has no live RDRAM through watched end {required_end:#x}"
    );
    // SAFETY: this hook runs on the currently executing guest coroutine before
    // suspension. The process allocation is stable, and reads finish before
    // the yielder can transfer control to another coroutine.
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    // Suspension is a dispatch boundary, so the flush reconciles the whole
    // watched region -- 1 MiB on WM2000 -- every time a coroutine yields.
    // Hand over the view so that scan is one `memcmp` per range rather than a
    // per-byte rebuild of the region.
    //
    // SAFETY: `rdram`/`rdram_len` describe the same stable process allocation
    // asserted non-null and covering the watched end above, and the guard
    // ends inside this call.
    let rdram_guard = unsafe { crate::rdram_view::ProcessRdram::new(rdram, rdram_len) };
    let view = rdram_guard.view();
    live.flush_active_host_abi_transaction_from_view(
        thread,
        |physical| unsafe { storage.read_u8(fn64_runtime::RdramAddr::from_offset(physical)) },
        Some(&view),
        write_bound,
    );
    true
}

/// Move-only ownership of one synchronous child writer publication.
///
/// Dropping an uncommitted canonical token poisons the mutation owner. This
/// closes the unwind interleaving `parent prefix committed -> child mutates ->
/// child unwinds -> parent/guest resumes`: no later dispatch can accept the
/// possibly-partial child image as an unattributed host suffix.
pub(crate) struct CatalogNestedWriterTransactionV1 {
    live: Option<CanonicalLiveBlockProgramV1>,
    transaction_id: Option<u64>,
    thread: Option<ThreadId>,
    operation: &'static str,
    committed: bool,
}

impl CatalogNestedWriterTransactionV1 {
    /// A transaction for the public attributed host-memory API
    /// (`super::host_memory`), which writes on behalf of code outside the
    /// guest rather than on behalf of a running thread.
    pub(super) fn for_host_memory_api(
        live: CanonicalLiveBlockProgramV1,
        transaction_id: u64,
    ) -> Self {
        Self {
            live: Some(live),
            transaction_id: Some(transaction_id),
            thread: None,
            operation: "host memory api",
            committed: false,
        }
    }

    /// A transaction with nothing to journal, for a live program that has no
    /// canonical mutation state. `commit_with_optional_view` is then a no-op,
    /// so callers do not need a second code path.
    pub(super) fn inert() -> Self {
        Self {
            live: None,
            transaction_id: None,
            thread: None,
            operation: "host memory api (no mutation state)",
            committed: false,
        }
    }

    pub(super) fn is_canonical(&self) -> bool {
        self.transaction_id.is_some()
    }

    fn assert_thread_owner(&self) {
        if let Some(expected) = self.thread {
            assert_eq!(
                crate::ACTIVE_THREAD_ID.with(Cell::get),
                Some(expected),
                "{} child writer transaction changed guest-thread owner before commit",
                self.operation
            );
        }
    }

    /// Commit the child writer transaction, optionally handing over an RDRAM
    /// view.
    ///
    /// The byte reader is still required -- `seal_with` genuinely needs one --
    /// but when a view is available the changed-byte scan runs word-wise
    /// (`changed_ranges_from_view`: one `memcmp` per watched range, then a
    /// copy of only the differing bytes) instead of rebuilding the entire
    /// watched region through the per-byte closure. On WM2000 the watched
    /// region is the 1 MiB boot bank, and profiling attributed 9.3% of self
    /// time to this commit path, nearly all of it in that per-byte `collect`.
    pub(super) fn commit_with_optional_view(
        self,
        read_physical_byte: impl FnMut(u32) -> u8,
        view: Option<&fn64_runtime::RdramView<'_>>,
    ) {
        self.commit_with_optional_view_and_changed(read_physical_byte, view, None);
    }

    /// Commit when the caller just proved watched RDRAM clean and wrote only
    /// inside the exact span used to derive `reused_changed`.
    pub(super) fn commit_with_reused_changed(
        self,
        read_physical_byte: impl FnMut(u32) -> u8,
        view: &fn64_runtime::RdramView<'_>,
        reused_changed: Vec<(u32, u32)>,
    ) {
        self.commit_with_optional_view_and_changed(
            read_physical_byte,
            Some(view),
            Some(reused_changed),
        );
    }

    fn commit_with_optional_view_and_changed(
        mut self,
        mut read_physical_byte: impl FnMut(u32) -> u8,
        view: Option<&fn64_runtime::RdramView<'_>>,
        reused_changed: Option<Vec<(u32, u32)>>,
    ) {
        self.assert_thread_owner();
        if let Some(live) = &self.live {
            if let Some(transaction_id) = self.transaction_id {
                live.mutation_state
                    .as_ref()
                    .expect("canonical child writer token lost its mutation state")
                    .borrow()
                    .assert_active_child_transaction(transaction_id);
            }
            match (view, reused_changed) {
                (Some(view), Some(changed)) => {
                    live.invalidate_pending_physical_writes_reusing_changed(
                        view,
                        &mut read_physical_byte,
                        changed,
                    );
                }
                (Some(view), None) => {
                    live.invalidate_pending_physical_writes_from_view(
                        view,
                        &mut read_physical_byte,
                    );
                }
                (None, _) => {
                    live.invalidate_pending_physical_writes_with(&mut read_physical_byte);
                }
            }
            discard_executable_write_boundary_if_external();
            if let Some(transaction_id) = self.transaction_id {
                live.mutation_state
                    .as_ref()
                    .expect("canonical child writer token lost its mutation state")
                    .borrow_mut()
                    .finish_child_transaction(transaction_id);
            }
        }
        self.committed = true;
    }

    pub(crate) fn commit(self, rdram: &[u8]) {
        let view = fn64_runtime::RdramView::from_storage(rdram);
        if let Some(live) = &self.live {
            live.retire_changed_overlays(rdram);
        }
        self.commit_with_optional_view(
            |physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)),
            Some(&view),
        );
    }

    pub(super) fn commit_changed_bytes(self, rdram: &[u8], notify: impl Fn(u32, u32)) {
        self.assert_thread_owner();
        let live = self
            .live
            .as_ref()
            .expect("canonical child writer transaction lost its live owner");
        let state = live
            .mutation_state
            .as_ref()
            .expect("canonical child writer transaction has no mutation state");
        let view = fn64_runtime::RdramView::from_storage(rdram);
        // The dispatch reconcile short-circuits an unchanged region with one
        // `memcmp` per range; this path was the remaining asymmetry, copying
        // and word-reversing the whole watched region to build a snapshot
        // whose only use is `current_changed_ranges`. When nothing changed
        // that list is empty and the `notify` loop below has no iterations,
        // so skipping the snapshot cannot change what is notified.
        // `changed_ranges_from_view` subsumes the `matches_view` short-circuit
        // it replaces: it settles "nothing changed" with the same `memcmp` per
        // range and returns an empty list, so the `notify` loop below has no
        // iterations -- and when something DID change it names the bytes
        // without the snapshot the old form had to build to find them.
        //
        // `None` means an unmapped watched byte; the copying path below then
        // raises the panic that owes, exactly as before.
        let view_changed = state.borrow().changed_ranges_from_view(&view);
        let (changed, reusable_changed) = match view_changed {
            Some(changed) => (changed.clone(), Some(changed)),
            None => {
                let snapshot = state.borrow().read_snapshot_from_view(&view);
                (state.borrow().current_changed_ranges(&snapshot), None)
            }
        };
        super::exception_forensics::publish_batch(Some(view), changed.iter().copied(), notify);
        // Hand `reusable_changed` down instead of calling `self.commit(rdram)`:
        // `changed_ranges_from_view` above already consumed the continuing
        // mprotect barrier window and re-protected faulted pages, so a second
        // barrier scan inside `commit` would see an empty dirty set and drop
        // the baseline update. For the same reason a view that could not
        // answer is not handed down at all (#355).
        let read = |physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical));
        live.retire_changed_overlays(rdram);
        match reusable_changed {
            Some(changed) => self.commit_with_reused_changed(read, &view, changed),
            None => self.commit_with_optional_view(read, None),
        }
    }
}

/// Commit the selected `OSThread *` mirror through the canonical executable
/// mutation owner before the selected coroutine can execute. Compatibility
/// lanes return `false` and retain the legacy raw publication in `host.rs`.
///
/// This publication uses the HostAbi writer channel but intentionally does
/// not enter the host-call lifecycle trace: scheduler selection has no guest
/// call target/resume pair. Consequently the existing host-call-only
/// completion receipt remains open rather than miscounting this boundary.
pub(crate) fn commit_scheduler_running_thread_mirror(
    origin: SchedulerRunningThreadMirrorV1,
) -> bool {
    let live = with_host(|host| host.canonical_recompiled_program.clone());
    let Some(live) = live else {
        return false;
    };
    let Some(state) = live.mutation_state.as_ref() else {
        return false;
    };
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    let physical_start = origin.global.offset();
    let physical_end = physical_start
        .checked_add(4)
        .expect("scheduler running-thread mirror range overflow");
    assert!(
        !rdram.is_null() && usize::try_from(physical_end).unwrap() <= rdram_len,
        "scheduler running-thread mirror for selected thread {} exceeds registered RDRAM: [{physical_start:#010x}, {physical_end:#010x}) vs {rdram_len:#x}",
        origin.selected_thread
    );

    // SAFETY: scheduler selection runs between coroutine resumes. The process
    // allocation is stable, and all raw reads/writes finish before the selected
    // coroutine receives RunToken.
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    // Scheduler selection is a dispatch boundary, so this reconciles the whole
    // watched region -- 1 MiB on WM2000 -- every time a thread is picked.
    // Through the byte closure that is a bounds check and a lane XOR per byte;
    // the view path copies word-wise. Same bytes, same digests.
    //
    // SAFETY: `rdram`/`rdram_len` describe the same stable process allocation
    // asserted non-null and in-range above, and the guard ends inside this
    // call.
    let rdram_guard = unsafe { crate::rdram_view::ProcessRdram::new(rdram, rdram_len) };
    let view = rdram_guard.view();
    live.reconcile_before_dispatch_from_view(&view, |physical| unsafe {
        storage.read_u8(RdramAddr::from_offset(physical))
    });
    if unsafe { storage.read_u32(origin.global) } == origin.handle {
        return true;
    }

    let transaction_id = state.borrow_mut().begin_child_transaction();
    let transaction = CatalogNestedWriterTransactionV1 {
        live: Some(live.clone()),
        transaction_id: Some(transaction_id),
        thread: None,
        operation: "scheduler running-thread mirror",
        committed: false,
    };
    unsafe { storage.write_u32(origin.global, origin.handle) };
    fn64_cpu_runtime::notify_host_abi_write(physical_start, 4);
    // `reconcile_before_dispatch_from_view` above just proved every watched
    // byte equals `expected`, and only `[physical_start, physical_end)` was
    // written since. Diff that exact 4-byte span instead of rescanning all
    // promoted hot pages; debug builds cross-check against a fresh full scan.
    let reused_changed = state
        .borrow()
        .changed_ranges_in_spans(&view, &[(physical_start, physical_end)]);
    let read = |physical| unsafe { storage.read_u8(RdramAddr::from_offset(physical)) };
    // `changed_ranges_in_spans` never touches the barrier, so the scanning form
    // still makes this boundary's one consuming read.
    match reused_changed {
        Some(changed) => transaction.commit_with_reused_changed(read, &view, changed),
        None => transaction.commit_with_optional_view(read, Some(&view)),
    }
    true
}

impl Drop for CatalogNestedWriterTransactionV1 {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let Some(state) = self
            .live
            .as_ref()
            .and_then(|live| live.mutation_state.as_ref())
        else {
            return;
        };
        state.borrow_mut().poison(format!(
            "{} child writer transaction unwound before commit",
            self.operation
        ));
    }
}

pub(crate) fn begin_catalog_nested_writer(
    rdram: &[u8],
    operation: &'static str,
) -> CatalogNestedWriterTransactionV1 {
    fn64_cpu_runtime::runtime::RdramOwner::assert_publisher(rdram.as_ptr());
    clean_handoff::set_post_yield_executor_clean(false);
    clean_handoff::clear_host_tx_hints();
    let thread = crate::ACTIVE_THREAD_ID.with(Cell::get);
    let live = with_host(|host| host.canonical_recompiled_program.clone());
    if let Some(live) = &live {
        if let Some(state) = &live.mutation_state {
            state.borrow().assert_not_poisoned();
        }
        if let Some(thread) = thread {
            // Hand the view over as well as the byte reader, exactly as
            // `checkpoint_catalog_host_transaction_before_suspend` does.
            //
            // This was the last caller of the view-less
            // `flush_active_host_abi_transaction_with`. Without a view,
            // `flush_host_abi_transaction_inner` cannot take the
            // `changed_ranges_from_view` arm and falls to
            // `read_snapshot(&mut read_physical_byte)` -- the whole watched
            // region rebuilt through a per-byte closure -- and then hands
            // `None` down again, so `invalidate_pending_physical_writes_inner`
            // repeats it. On WM2000 that region is the 1 MiB boot bank and
            // this runs on every nested-writer entry (RSP LLE dispatch, HLE
            // rspboot, verified-audio publication, tracked renderer/RSP
            // publication), so the seam paid two per-byte rebuilds per entry.
            //
            // The byte reader stays: `changed_ranges_from_view` returns `None`
            // for an unsealed state or a watched byte outside storage, and the
            // copying fallback must remain reachable so the panic an unmapped
            // byte owes is raised by the code that owes it. Passing `Some`
            // only opts into the ATTEMPT; it removes no fallback.
            let view = fn64_runtime::RdramView::from_storage(rdram);
            live.flush_active_host_abi_transaction_from_view(
                thread,
                |physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)),
                Some(&view),
                clean_handoff::HostWriteBound::Unknown,
            );
        }
    }
    let transaction_id = live.as_ref().and_then(|live| {
        live.mutation_state
            .as_ref()
            .map(|state| state.borrow_mut().begin_child_transaction())
    });
    CatalogNestedWriterTransactionV1 {
        live,
        transaction_id,
        thread,
        operation,
        committed: false,
    }
}

/// Test-only ownership token for replacing executable-write preflight inputs.
///
/// The token is thread-bound because the guarded state lives in thread-local
/// storage. Nested scopes are supported and restore the immediately preceding
/// state, including while unwinding from an expected loud trap.
#[cfg(any(test, feature = "render-test-support"))]
#[must_use = "dropping the guard restores the prior executable-write preflight state"]
pub(crate) struct TestExecutableWritePreflightState {
    prior_ranges: ExecutableRanges<1>,
    prior_pending: Vec<(u32, u32)>,
    prior_attributed: Vec<GuestWriteEvent>,
    _thread_bound: std::marker::PhantomData<Rc<()>>,
}

#[cfg(any(test, feature = "render-test-support"))]
impl Drop for TestExecutableWritePreflightState {
    fn drop(&mut self) {
        EXECUTABLE_WRITE_RANGES.with(|ranges| {
            PENDING_EXECUTABLE_WRITES.with(|pending| {
                let mut ranges = ranges.borrow_mut();
                let mut pending = pending.borrow_mut();
                *ranges = std::mem::take(&mut self.prior_ranges);
                super::publish_guest_write_boundary_ranges_from(
                    1,
                    ranges.registered(),
                    ranges.bounds(),
                );
                *pending = std::mem::take(&mut self.prior_pending);
            });
        });
        PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| {
            *pending.borrow_mut() = std::mem::take(&mut self.prior_attributed);
        });
    }
}

#[cfg(any(test, feature = "render-test-support"))]
pub(crate) fn scoped_test_executable_write_preflight_state(
    ranges: Vec<(u32, u32)>,
    pending: Vec<(u32, u32)>,
) -> TestExecutableWritePreflightState {
    let mut scoped = ExecutableRanges::<1>::new();
    scoped.extend(ranges);
    let (prior_ranges, prior_pending) = EXECUTABLE_WRITE_RANGES.with(|current_ranges| {
        PENDING_EXECUTABLE_WRITES.with(|current_pending| {
            let mut current_ranges = current_ranges.borrow_mut();
            let mut current_pending = current_pending.borrow_mut();
            (
                std::mem::replace(&mut *current_ranges, scoped),
                std::mem::replace(&mut *current_pending, pending),
            )
        })
    });
    let prior_attributed = PENDING_ATTRIBUTED_EXECUTABLE_WRITES
        .with(|current| std::mem::take(&mut *current.borrow_mut()));
    TestExecutableWritePreflightState {
        prior_ranges,
        prior_pending,
        prior_attributed,
        _thread_bound: std::marker::PhantomData,
    }
}

/// Reject a planned host publication that would require fallible executable
/// generation after the guest bytes become visible.
///
/// The verified-audio adapter has no transaction spanning RDRAM, device state,
/// and native-code installation. This read-only check lets ordinary audio-data
/// writes proceed while forcing executable writes to remain on the interpreter
/// path until such a transaction exists.
#[cfg(test)]
pub(crate) fn preflight_non_executable_host_writes(
    writes: &[(usize, usize)],
) -> Result<(), String> {
    EXECUTABLE_WRITE_RANGES.with(|ranges| {
        let ranges = ranges.borrow();
        let ranges = ranges.registered();
        let pending = PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow().clone());
        for (start, len) in pending {
            let end = start.saturating_add(len);
            if let Some(&(executable_start, executable_end)) = ranges
                .iter()
                .find(|&&(executable_start, executable_end)| {
                    start < executable_end && end > executable_start
                })
            {
                return Err(format!(
                    "pending host write [{start:#010x}, {end:#010x}) overlaps live executable region [{executable_start:#010x}, {executable_end:#010x}); transactional executable publication is unavailable"
                ));
            }
        }
        for &(start, end) in writes {
            let start = u32::try_from(start)
                .map_err(|_| format!("host write start {start:#x} exceeds physical address space"))?;
            let end = u32::try_from(end)
                .map_err(|_| format!("host write end {end:#x} exceeds physical address space"))?;
            if let Some(&(executable_start, executable_end)) = ranges
                .iter()
                .find(|&&(executable_start, executable_end)| {
                    start < executable_end && end > executable_start
                })
            {
                return Err(format!(
                    "verified audio write [{start:#010x}, {end:#010x}) overlaps live executable region [{executable_start:#010x}, {executable_end:#010x}); transactional executable publication is unavailable"
                ));
            }
        }
        Ok(())
    })
}

fn pause_active_recompiled_thread() {
    crate::suspend_active_coroutine(fn64_runtime::Yield::PauseSelf);
}

// Whole functions have no slice exit at which to drain deferred stalls.
// Sample first, so a cart read cannot expire its own posted word.
fn read_function_mmio(vaddr: u64) -> Option<u32> {
    let word = crate::pi::read_raw_mmio_word(vaddr)?;
    crate::charge_function_mmio_access(vaddr, fn64_runtime::device::access_cost::MmioAccess::Read);
    Some(word)
}

/// The Rust block lanes' word-MMIO hooks. Each handled access records its device
/// stall (`fn64_runtime::device::access_cost`), which the runner charges at
/// the slice's checkpoint; the generated-C lane charges the same table.
pub(super) fn read_raw_mmio(vaddr: u64) -> Option<u32> {
    let elapsed = fn64_runtime::Cycles::new(fn64_cpu_runtime::mmio_elapsed_cycles());
    let value = crate::pi::read_raw_mmio_word_at(vaddr, elapsed)?;
    fn64_cpu_runtime::charge_mmio_stall_cycles(crate::pi::mmio_access_cycles(
        vaddr,
        fn64_runtime::device::access_cost::MmioAccess::Read,
    ));
    Some(value)
}

pub(super) fn write_raw_mmio(vaddr: u64, value: u32) -> bool {
    let elapsed = fn64_runtime::Cycles::new(fn64_cpu_runtime::mmio_elapsed_cycles());
    let deadline_before = crate::host::device_deadline();
    let handled = crate::pi::write_raw_mmio_word_at(vaddr, value, elapsed);
    if handled {
        fn64_cpu_runtime::charge_mmio_stall_cycles(crate::pi::mmio_access_cycles(
            vaddr,
            fn64_runtime::device::access_cost::MmioAccess::Write,
        ));
        // Interleaving closed: a slice computes `event_horizon()` once on entry,
        // so a raw device write inside the slice (e.g. a short PI/SI/SP/AI DMA)
        // can schedule a completion deadline earlier than the open slice's
        // budget. Ending the slice after the store commits the clock and lets
        // the next slice clamp its budget to the new horizon instead of running
        // thousands of instructions past the overdue device interrupt.
        if in_translated_dispatch()
            && crate::host::device_deadline()
                .is_some_and(|after| deadline_before.is_none_or(|before| after < before))
        {
            fn64_cpu_runtime::request_interrupt_window_boundary();
        }
    }
    handled
}

pub(super) fn record_recompiled_unsupported(context: &str) {
    fn64_runtime::record_unsupported_event(
        fn64_runtime::UnsupportedSubsystem::Recompiler,
        "recompiler.cpu.unsupported-instruction",
        context,
        Some(fn64_runtime::Cycles::new(crate::sim_time())),
        fn64_runtime::UnsupportedDisposition::LoudTrap,
    );
}

pub(crate) fn recompiled_gap_panic(context: impl Into<String>) -> ! {
    let context = context.into();
    record_recompiled_unsupported(&context);
    // These panics fire inside non-unwinding generated code, so the process
    // ABORTS -- any diagnostic printed at normal exit never runs. WM2000's
    // AotMiss is exactly that case: the question is which PI DMA delivered
    // the executable image, and by the time the harness could report it the
    // process is gone. Dump here, where the evidence still exists.
    if crate::recompiled::spin_telemetry::spin_telemetry_enabled() {
        let snap = crate::recompiled::spin_telemetry::copy_spin_telemetry_snapshot();
        eprintln!("[spin-telemetry] {}", snap.format_compact());
    }
    if crate::diag_env::diag_env_present("FN64_DEVICE_ADVANCE_CENSUS") {
        crate::pi::DEVICE_ADVANCE_CENSUS.with(|c| {
            let c = c.borrow();
            let total: u64 = c.iter().sum();
            eprintln!(
                "[device-census] total={total} lag+due={} lag+nothing={} current+due={} current+nothing={}",
                c[0], c[1], c[2], c[3],
            );
        });
    }
    if crate::diag_env::diag_env_present("FN64_BLOCK_PI_DMA_DUMP") {
        eprintln!("[pi-dma] transfers preceding: {context}");
        for event in crate::copy_device_trace() {
            let (tag, request) = match event.kind {
                fn64_runtime::DeviceTraceKind::PiDmaStarted(request) => ("started", request),
                fn64_runtime::DeviceTraceKind::PiBytesCommitted(request) => ("committed", request),
                _ => continue,
            };
            eprintln!(
                "[pi-dma] {tag} dram={:#010x} len={:#x} dir={:?}",
                request.dram_addr.offset(),
                request.len,
                request.direction,
            );
        }
        // The DMA proved the overlay arrives complete and correct, so whatever
        // changed it did so afterwards. The journal watches that region and
        // attributes every writer, which is the one thing that names it.
        let live = crate::with_host(|host| host.canonical_recompiled_program.clone());
        if let Some(journal) = live.and_then(|live| live.mutation_evidence_snapshot()) {
            eprintln!(
                "[journal] entries={} watched={:?} pending_attributed={}",
                journal.entries.len(),
                journal
                    .watched_ranges
                    .iter()
                    .map(|range| (range.physical_start, range.physical_end))
                    .collect::<Vec<_>>(),
                journal.pending_attributed_writes,
            );
            for entry in &journal.entries {
                for declaration in &entry.declared_writes {
                    eprintln!(
                        "[journal] seq={} channel={:?} [{:#010x},{:#010x})",
                        entry.sequence,
                        declaration.channel,
                        declaration.physical_start,
                        declaration.physical_end,
                    );
                }
                for changed in &entry.changed_ranges {
                    eprintln!(
                        "[journal] seq={} CHANGED [{:#010x},{:#010x})",
                        entry.sequence, changed.physical_start, changed.physical_end,
                    );
                }
            }
        }
    }
    // Unwind pure-Rust recompiled frames so any live `RefMut` (e.g.
    // `dynamic_host_bindings`) drops cleanly before the coroutine-root
    // `guest_boundary("recompiled_guest", ...)` converts the panic into a
    // recoverable `GuestCrashReport`.
    panic!("{context}")
}

/// Create and start thread 0 with a typed recompiled entrypoint on fn64's existing
/// single executor. No second executor, RDRAM allocation, or host thread is
/// created.
///
/// # Safety
/// `rdram` must address `rdram_len` live bytes for every coroutine's lifetime,
/// exactly like [`crate::boot_thread0`]'s existing C ABI contract.
pub unsafe fn boot_thread0(
    rdram: *mut u8,
    rdram_len: usize,
    lookup: Lookup,
    entry: RecompFunc,
    thread_id: ThreadId,
    priority: Priority,
) {
    unsafe {
        boot_thread0_config(
            rdram, rdram_len, lookup, entry, None, None, None, thread_id, priority,
        )
    };
}

/// Boot the function lane from an identity-checked IPL3 handoff rather than
/// synthesizing an empty CPU context at the ROM entrypoint.
///
/// The context's authenticated entry PC is resolved through `lookup` only
/// after its schema, installed ROM, and configured TV clock have matched.
///
/// This restores CPU and CP0 state only. [`BootContext`] deliberately carries
/// no pending RCP transaction or device-register image, so this function makes
/// no claim that an IPL3-era device event has also been restored.
///
/// # Safety
/// Identical to [`boot_thread0`]. `lookup` must describe the generated
/// artifact bound to the installed ROM.
#[allow(clippy::too_many_arguments)]
pub unsafe fn boot_thread0_with_boot_context(
    rdram: *mut u8,
    rdram_len: usize,
    lookup: Lookup,
    boot_context: BootContext,
    thread_id: ThreadId,
    priority: Priority,
) {
    let entry_pc = GuestPc::new(boot_context.entry_pc);
    validate_boot_context(entry_pc, &boot_context);
    let entry = lookup(entry_pc.get());
    unsafe {
        boot_thread0_config(
            rdram,
            rdram_len,
            lookup,
            entry,
            None,
            None,
            Some(boot_context),
            thread_id,
            priority,
        )
    };
}

/// Boot the function lane while binding its stable generated-artifact
/// identity for pointer-independent release evidence.
///
/// # Safety
/// Identical to [`boot_thread0`]. The identity describes the native artifact
/// containing both `lookup` and `entry`; it is not derived from either pointer.
#[allow(clippy::too_many_arguments)]
pub unsafe fn boot_thread0_with_artifact_identity(
    rdram: *mut u8,
    rdram_len: usize,
    lookup: Lookup,
    entry: RecompFunc,
    artifact_identity: ProgramArtifactIdentity,
    thread_id: ThreadId,
    priority: Priority,
) {
    unsafe {
        boot_thread0_config(
            rdram,
            rdram_len,
            lookup,
            entry,
            Some(artifact_identity),
            None,
            None,
            thread_id,
            priority,
        )
    };
}

/// Boot an artifact emitted with authoritative whole-function entry
/// observation enabled.
///
/// `schema` must be the generated artifact's
/// `FN64_FUNCTION_ENTRY_OBSERVATION_SCHEMA` export.
///
/// # Safety
/// Identical to [`boot_thread0`]. The artifact identity and schema must both
/// describe the native artifact containing `lookup` and `entry`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn boot_thread0_with_execution_observation(
    rdram: *mut u8,
    rdram_len: usize,
    lookup: Lookup,
    entry: RecompFunc,
    artifact_identity: ProgramArtifactIdentity,
    schema: FunctionEntryObservationSchema,
    thread_id: ThreadId,
    priority: Priority,
) {
    unsafe {
        boot_thread0_config(
            rdram,
            rdram_len,
            lookup,
            entry,
            Some(artifact_identity),
            Some(schema),
            None,
            thread_id,
            priority,
        )
    };
}

#[allow(clippy::too_many_arguments)]
unsafe fn boot_thread0_config(
    rdram: *mut u8,
    rdram_len: usize,
    lookup: Lookup,
    entry: RecompFunc,
    artifact_identity: Option<ProgramArtifactIdentity>,
    observation_schema: Option<FunctionEntryObservationSchema>,
    boot_context: Option<BootContext>,
    thread_id: ThreadId,
    priority: Priority,
) {
    match (artifact_identity, observation_schema) {
        (Some(identity), Some(schema)) => {
            set_entry_lookup_with_execution_observation(lookup, rdram_len, identity, schema);
        }
        (identity, None) => set_entry_lookup_config(lookup, rdram_len, identity),
        (None, Some(_)) => {
            panic!("function entry observation requires a stable generated-artifact identity")
        }
    }
    unsafe { crate::register_process_rdram(rdram, rdram_len) };
    fn64_cpu_runtime::set_host_pause(Some(pause_active_recompiled_thread));
    // All writes in the shared bus table are posted (zero cycles).
    fn64_cpu_runtime::set_mmio_hooks_self_reporting(
        Some(read_function_mmio),
        Some(crate::pi::write_raw_mmio_word),
    );
    fn64_cpu_runtime::set_rcp_interrupt_line(super::runners::guest_rcp_interrupt_line());
    fn64_cpu_runtime::set_held_thread_switch(super::runners::host_held_thread_switch());

    let rdram_addr = rdram as usize;
    let boot_clock = boot_context.as_ref().map(|context| {
        (
            context.cp0.registers[9] as u32,
            context.cp0.registers[11] as u32,
            context.cp0.registers[13] & CpuInterruptLine::TIMER.cause_bit() as u64 != 0,
        )
    });
    let initial_rcp_interrupt_mask = crate::live_saved_rcp_interrupt_mask();
    with_executor(|exec| {
        if let Some((count, compare, timer_pending)) = boot_clock {
            exec.restore_cp0_clock(count, compare, timer_pending);
        }
        exec.create_thread_with_saved_rcp_interrupt_mask(
            thread_id,
            priority,
            initial_rcp_interrupt_mask,
            move |yielder, first_input| {
            let rdram_ptr = rdram_addr as *mut u8;
            with_active_yielder(thread_id, rdram_ptr, yielder, || {
                crate::guest_crash::guest_boundary("recompiled_guest", || {
                    let _ = first_input;
                    // SAFETY: the boot host guarantees the allocation outlives all
                    // executor coroutines and contains exactly `rdram_len` bytes.
                    let bytes = unsafe { std::slice::from_raw_parts_mut(rdram_ptr, rdram_len) };
                    let mut mem = Rdram::new(bytes);
                    let mut ctx = RsContext::new();
                    ctx.initialize_invalid_tlb_entries();
                    if let Some(context) = boot_context.as_ref() {
                        ctx.restore_boot_context(context)
                            .unwrap_or_else(|error| panic!("restoring function-lane BootContext: {error}"));
                        let mismatches = ctx
                            .boot_context_state_mismatches(context)
                            .expect("validating restored function-lane BootContext");
                        assert!(
                            mismatches.is_empty(),
                            "function-lane context differs from BootContext before 0x{:08x}: {mismatches:?}",
                            context.entry_pc,
                        );
                    }
                    super::runners::run_function_entry(entry, &mut ctx, &mut mem);
                });
            });
        });
        exec.start_thread(thread_id);
    });
}

/// Create and start thread 0 with the bank-qualified arbitrary-PC execution
/// program as the live owner. Each instruction checkpoint suspends back to
/// the existing executor, which charges guest instructions to virtual time
/// and services due devices before any coroutine resumes.
///
/// `boot_context` must be the black-box IPL3 handoff captured for the exact
/// installed normalized ROM. Its entry PC and TV standard are checked before
/// the coroutine is created.
///
/// # Safety
/// `rdram` must address `rdram_len` live bytes for every coroutine's lifetime,
/// exactly like [`boot_thread0`]'s existing shared-allocation contract.
#[allow(clippy::too_many_arguments)]
pub unsafe fn boot_thread0_block_program(
    rdram: *mut u8,
    rdram_len: usize,
    program: BlockProgram,
    entry: ExecutionKey,
    boot_context: BootContext,
    entry_lookup: ProgramEntryLookup,
    transfer_lookup: ProgramTransferLookup,
    budget: InstructionBudget,
    thread_id: ThreadId,
    priority: Priority,
) {
    unsafe {
        boot_thread0_block_program_config(
            rdram,
            rdram_len,
            program,
            entry,
            boot_context,
            entry_lookup,
            transfer_lookup,
            budget,
            None,
            thread_id,
            priority,
        )
    };
}

/// Boot the block lane while binding the stable artifact which supplies its
/// entry/transfer resolver implementations.
///
/// # Safety
/// Identical to [`boot_thread0_block_program`].
#[allow(clippy::too_many_arguments)]
pub unsafe fn boot_thread0_block_program_with_artifact_identity(
    rdram: *mut u8,
    rdram_len: usize,
    program: BlockProgram,
    entry: ExecutionKey,
    boot_context: BootContext,
    entry_lookup: ProgramEntryLookup,
    transfer_lookup: ProgramTransferLookup,
    budget: InstructionBudget,
    dispatch_artifact_identity: ProgramArtifactIdentity,
    thread_id: ThreadId,
    priority: Priority,
) {
    unsafe {
        boot_thread0_block_program_config(
            rdram,
            rdram_len,
            program,
            entry,
            boot_context,
            entry_lookup,
            transfer_lookup,
            budget,
            Some(dispatch_artifact_identity),
            thread_id,
            priority,
        )
    };
}

/// Boot the callback-free canonical static catalog lane.
///
/// The consumed install is the sole owner of the program, entry, instruction
/// budget, host targets, and dispatch identity. Dynamic image activation is
/// intentionally unavailable in this first authority-capable path: an image
/// change traps loudly instead of entering a legacy builder or resolver.
///
/// # Safety
/// `rdram` must address `rdram_len` live bytes for every coroutine's lifetime,
/// exactly like [`boot_thread0_block_program`].
#[allow(clippy::too_many_arguments)]
pub unsafe fn boot_thread0_catalog_program_v1(
    rdram: *mut u8,
    rdram_len: usize,
    install: CatalogResolverInstallV1,
    boot_context: BootContext,
    thread_id: ThreadId,
    priority: Priority,
) {
    let entry = install.entry();
    validate_boot_context(entry.pc, &boot_context);
    let live = set_catalog_block_program(install, rdram_len);
    unsafe {
        boot_thread0_catalog_live_v1(
            rdram,
            rdram_len,
            live,
            entry,
            boot_context,
            thread_id,
            priority,
        )
    };
}

/// Boot the canonical catalog with explicit operational exact-unit fallback.
/// The dynamic catalog is source-bound and remains outside immutable static
/// program evidence; enabling it makes every static writer/release authority
/// constructor fail with `DynamicExecutionInstalled`.
///
/// # Safety
/// Identical to [`boot_thread0_catalog_program_v1`].
#[cfg(feature = "dynamic-mapped-runtime")]
#[allow(clippy::too_many_arguments)]
pub unsafe fn boot_thread0_catalog_program_with_dynamic_mapped_v1(
    rdram: *mut u8,
    rdram_len: usize,
    install: CatalogResolverInstallV1,
    boot_context: BootContext,
    thread_id: ThreadId,
    priority: Priority,
) {
    let entry = install.entry();
    validate_boot_context(entry.pc, &boot_context);
    let live = set_catalog_block_program(install, rdram_len);
    live.enable_dynamic_mapped_execution();
    unsafe {
        boot_thread0_catalog_live_v1(
            rdram,
            rdram_len,
            live,
            entry,
            boot_context,
            thread_id,
            priority,
        )
    };
}

/// Boot the canonical catalog lane with a closed, explicitly physically
/// backed precompiled-generation inventory.
///
/// # Safety
/// Identical to [`boot_thread0_catalog_program_v1`].
#[allow(clippy::too_many_arguments)]
pub unsafe fn boot_thread0_catalog_generation_program_v1(
    rdram: *mut u8,
    rdram_len: usize,
    install: CatalogGenerationInstallV1,
    boot_context: BootContext,
    thread_id: ThreadId,
    priority: Priority,
) {
    let entry = install.resolver.entry();
    validate_boot_context(entry.pc, &boot_context);
    assert!(
        install.resolver.overlays.is_none(),
        "{}",
        BootstrapImportErrorV1::OverlaysNeedDynamicRuntime
    );
    let live = set_catalog_generation_program(install, rdram_len);
    unsafe {
        boot_thread0_catalog_live_v1(
            rdram,
            rdram_len,
            live,
            entry,
            boot_context,
            thread_id,
            priority,
        )
    };
}

/// Boot the closed precompiled-generation catalog with explicit operational
/// exact-unit fallback for destinations absent from usable AOT.
///
/// # Safety
/// Identical to [`boot_thread0_catalog_generation_program_v1`].
#[cfg(feature = "dynamic-mapped-runtime")]
#[allow(clippy::too_many_arguments)]
pub unsafe fn boot_thread0_catalog_generation_program_with_dynamic_mapped_v1(
    rdram: *mut u8,
    rdram_len: usize,
    install: CatalogGenerationInstallV1,
    boot_context: BootContext,
    thread_id: ThreadId,
    priority: Priority,
) {
    let entry = install.resolver.entry();
    validate_boot_context(entry.pc, &boot_context);
    let live = set_catalog_generation_program(install, rdram_len);
    live.enable_dynamic_mapped_execution();
    unsafe {
        boot_thread0_catalog_live_v1(
            rdram,
            rdram_len,
            live,
            entry,
            boot_context,
            thread_id,
            priority,
        )
    };
}

/// Boot the canonical generation lane from an owned, validated bootstrap
/// allocation. Unlike the raw-pointer compatibility entry above, this API
/// retains allocation ownership inside HostState and initializes mutation
/// evidence from the bootstrap receipt before the first guest dispatch.
#[allow(clippy::too_many_arguments)]
pub fn boot_thread0_validated_catalog_generation_program_v1(
    validated: ValidatedBootstrapRdramV1,
    install: CatalogGenerationInstallV1,
    boot_context: BootContext,
    thread_id: ThreadId,
    priority: Priority,
) -> Result<(), BootstrapImportErrorV1> {
    validate_bootstrap_binding(&validated, &install)?;
    let receipt = validated.receipt.evidence();
    let installed_rom = with_host(|host| host.installed_rom);
    if !installed_rom.is_some_and(|installed| {
        installed.byte_len == receipt.rom_byte_len && installed.sha256 == receipt.rom_sha256
    }) {
        return Err(BootstrapImportErrorV1::InstalledRomMismatch);
    }
    if install.resolver.overlays.is_some() {
        return Err(BootstrapImportErrorV1::OverlaysNeedDynamicRuntime);
    }
    let entry = install.resolver.entry();
    validate_boot_context(entry.pc, &boot_context);
    let rdram_len = validated.storage.len();
    let live = set_catalog_program_parts(
        install.resolver,
        Some(install.generations),
        install.caches,
        rdram_len,
        Some(&validated),
    );
    let ValidatedBootstrapRdramV1 { storage, .. } = validated;
    let (rdram, installed_len) = crate::host::install_owned_process_rdram(storage);
    assert_eq!(installed_len, rdram_len);
    // SAFETY: HostState now exclusively owns this stable allocation, no guest
    // coroutine has been created or resumed, and all reads finish before the
    // thread-0 constructor below. The validator also rejects any pending
    // writer event or open transaction in the actual live mutation owner.
    let installed_guard = unsafe { crate::rdram_view::ProcessRdram::new(rdram, installed_len) };
    live.mint_bootstrap_writer_completion(installed_guard.storage())
        .unwrap_or_else(|error| panic!("minting bootstrap writer-channel authority: {error}"));
    // SAFETY: the just-installed owned allocation covers physical RDRAM and
    // cannot be moved while HostState retains it. This canonical typed-Rust
    // lane intercepts MMIO; the legacy generated-C sparse mirror is neither
    // read nor synchronized here.
    unsafe {
        boot_thread0_catalog_live_v1(
            rdram,
            rdram_len,
            live,
            entry,
            boot_context,
            thread_id,
            priority,
        );
    }
    Ok(())
}

/// Boot a validated, owned generation catalog with operational exact-unit
/// fallback for destinations absent from usable AOT.
///
/// This preserves the bootstrap, ROM, and executable-mutation provenance used
/// by the canonical generation lane, but deliberately does not mint static
/// writer-channel or release authority: dynamic execution is part of the
/// installed program from its first dispatch.
#[cfg(feature = "dynamic-mapped-runtime")]
#[allow(clippy::too_many_arguments)]
pub fn boot_thread0_validated_catalog_generation_program_with_dynamic_mapped_v1(
    validated: ValidatedBootstrapRdramV1,
    install: CatalogGenerationInstallV1,
    boot_context: BootContext,
    thread_id: ThreadId,
    priority: Priority,
) -> Result<(), BootstrapImportErrorV1> {
    validate_bootstrap_binding(&validated, &install)?;
    let receipt = validated.receipt.evidence();
    let installed_rom = with_host(|host| host.installed_rom);
    if !installed_rom.is_some_and(|installed| {
        installed.byte_len == receipt.rom_byte_len && installed.sha256 == receipt.rom_sha256
    }) {
        return Err(BootstrapImportErrorV1::InstalledRomMismatch);
    }
    let entry = install.resolver.entry();
    validate_boot_context(entry.pc, &boot_context);
    let rdram_len = validated.storage.len();
    let live = set_catalog_program_parts(
        install.resolver,
        Some(install.generations),
        install.caches,
        rdram_len,
        Some(&validated),
    );
    live.enable_dynamic_mapped_execution();
    let ValidatedBootstrapRdramV1 { storage, .. } = validated;
    let (rdram, installed_len) = crate::host::install_owned_process_rdram(storage);
    assert_eq!(installed_len, rdram_len);
    // SAFETY: HostState exclusively owns this stable allocation for the
    // lifetime of every executor coroutine created below.
    unsafe {
        boot_thread0_catalog_live_v1(
            rdram,
            rdram_len,
            live,
            entry,
            boot_context,
            thread_id,
            priority,
        );
    }
    Ok(())
}

/// Boot a validated, owned generation catalog while forcing its exact static
/// canonical entry once through the operational dynamic mapped executor.
///
/// The selected key must equal the install entry and resolve to itself in the
/// installed static catalog. The redirect remains armed across a zero-work
/// budget rejection and clears only after that attempted key charges work.
/// The immutable program and its identity are retained unchanged; withholding
/// is applied only at the unified dispatch seam and cannot mint static writer
/// or release authority.
#[cfg(feature = "dynamic-mapped-runtime")]
#[allow(clippy::too_many_arguments)]
pub fn boot_thread0_validated_catalog_generation_program_with_exact_static_key_withheld_v1(
    validated: ValidatedBootstrapRdramV1,
    install: CatalogGenerationInstallV1,
    withheld_static_key: ExecutionKey,
    boot_context: BootContext,
    thread_id: ThreadId,
    priority: Priority,
) -> Result<(), BootstrapImportErrorV1> {
    validate_bootstrap_binding(&validated, &install)?;
    let receipt = validated.receipt.evidence();
    let installed_rom = with_host(|host| host.installed_rom);
    if !installed_rom.is_some_and(|installed| {
        installed.byte_len == receipt.rom_byte_len && installed.sha256 == receipt.rom_sha256
    }) {
        return Err(BootstrapImportErrorV1::InstalledRomMismatch);
    }
    let entry = install.resolver.entry();
    validate_boot_context(entry.pc, &boot_context);
    let rdram_len = validated.storage.len();
    let live = set_catalog_program_parts(
        install.resolver,
        Some(install.generations),
        install.caches,
        rdram_len,
        Some(&validated),
    );
    live.enable_dynamic_mapped_execution_with_exact_static_key_withheld(withheld_static_key);
    let ValidatedBootstrapRdramV1 { storage, .. } = validated;
    let (rdram, installed_len) = crate::host::install_owned_process_rdram(storage);
    assert_eq!(installed_len, rdram_len);
    // SAFETY: HostState exclusively owns this stable allocation for the
    // lifetime of every executor coroutine created below.
    unsafe {
        boot_thread0_catalog_live_v1(
            rdram,
            rdram_len,
            live,
            entry,
            boot_context,
            thread_id,
            priority,
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn boot_thread0_catalog_live_v1(
    rdram: *mut u8,
    rdram_len: usize,
    live: CanonicalLiveBlockProgramV1,
    entry: ExecutionKey,
    boot_context: BootContext,
    thread_id: ThreadId,
    priority: Priority,
) {
    unsafe { crate::register_process_rdram(rdram, rdram_len) };
    fn64_cpu_runtime::set_host_pause(Some(pause_active_recompiled_thread));
    fn64_cpu_runtime::set_mmio_hooks_self_reporting(Some(read_raw_mmio), Some(write_raw_mmio));
    fn64_cpu_runtime::set_rcp_interrupt_line(super::runners::guest_rcp_interrupt_line());
    fn64_cpu_runtime::set_held_thread_switch(super::runners::host_held_thread_switch());

    let rdram_addr = rdram as usize;
    let boot_return_pc = boot_context.gprs[31] as u32;
    // The coroutine implementation transfers the closure onto its native
    // stack with a fixed 1 KiB object limit. Keep the growing canonical owner
    // behind one pointer so adding evidence fields cannot silently make boot
    // construction exceed that architectural transfer bound.
    let live = Rc::new(live);
    let initial_rcp_interrupt_mask = crate::live_saved_rcp_interrupt_mask();
    with_executor(|exec| {
        exec.restore_cp0_clock(
            boot_context.cp0.registers[9] as u32,
            boot_context.cp0.registers[11] as u32,
            boot_context.cp0.registers[13] & CpuInterruptLine::TIMER.cause_bit() as u64 != 0,
        );
        exec.create_thread_with_saved_rcp_interrupt_mask(
            thread_id,
            priority,
            initial_rcp_interrupt_mask,
            move |yielder, first_input| {
                let rdram_ptr = rdram_addr as *mut u8;
                with_active_yielder(thread_id, rdram_ptr, yielder, || {
                    crate::guest_crash::guest_boundary("recompiled_guest", || {
                        let _ = first_input;
                        // SAFETY: the boot host guarantees this one allocation
                        // outlives every executor coroutine.
                        let bytes = unsafe { std::slice::from_raw_parts_mut(rdram_ptr, rdram_len) };
                        let mut mem = Rdram::new(bytes);
                        let mut ctx = RsContext::new();
                        ctx.initialize_invalid_tlb_entries();
                        ctx.restore_boot_context(&boot_context)
                            .unwrap_or_else(|error| panic!("restoring catalog BootContext: {error}"));
                        validate_restored_catalog_boot_context(entry, &boot_context, &ctx);
                        ctx.set_thread_return_pc(Some(boot_return_pc));
                        run_catalog_block_program(live.as_ref(), entry, &mut ctx, &mut mem);
                    });
                });
            },
        );
        exec.start_thread(thread_id);
    });
}

fn validate_boot_context(entry: GuestPc, boot_context: &BootContext) {
    boot_context
        .validate_for_entry(entry.get())
        .unwrap_or_else(|error| panic!("BootContext rejected: {error}"));
    let expected_tv_type = match boot_context.region.tv_standard {
        BootTvStandard::Ntsc => fn64_runtime::TvType::Ntsc,
        BootTvStandard::Pal => fn64_runtime::TvType::Pal,
        BootTvStandard::Mpal => fn64_runtime::TvType::Mpal,
    };
    with_host(|host| {
        let installed = host
            .installed_rom
            .unwrap_or_else(|| panic!("BootContext requires an installed ROM"));
        assert_eq!(
            installed.sha256,
            boot_context.normalized_rom_sha256.bytes(),
            "BootContext normalized ROM identity does not match the installed ROM"
        );
        assert_eq!(
            host.device_fabric.tv_type(),
            Some(expected_tv_type),
            "BootContext TV standard does not match the configured device fabric"
        );
    });
}

pub(super) fn validate_restored_catalog_boot_context(
    entry: ExecutionKey,
    boot_context: &BootContext,
    ctx: &RsContext,
) {
    assert_eq!(
        entry.pc.get(),
        boot_context.entry_pc,
        "catalog dispatch entry differs from the validated BootContext entry"
    );
    let mismatches = ctx
        .boot_context_state_mismatches(boot_context)
        .expect("validating restored catalog BootContext");
    assert!(
        mismatches.is_empty(),
        "catalog context differs from BootContext before first unified dispatch: {mismatches:?}"
    );
}

#[allow(clippy::too_many_arguments)]
unsafe fn boot_thread0_block_program_config(
    rdram: *mut u8,
    rdram_len: usize,
    program: BlockProgram,
    entry: ExecutionKey,
    boot_context: BootContext,
    entry_lookup: ProgramEntryLookup,
    transfer_lookup: ProgramTransferLookup,
    budget: InstructionBudget,
    dispatch_artifact_identity: Option<ProgramArtifactIdentity>,
    thread_id: ThreadId,
    priority: Priority,
) {
    validate_boot_context(entry.pc, &boot_context);

    let live = LiveBlockProgram {
        program: Rc::new(RefCell::new(program)),
        entry_lookup,
        transfer_lookup,
        budget,
        dispatch_artifact_identity,
        executable_regions: Rc::new(RefCell::new(Vec::new())),
        precompiled_generations: Rc::new(RefCell::new(None)),
    };
    set_block_program(live.clone(), rdram_len);
    unsafe { crate::register_process_rdram(rdram, rdram_len) };
    fn64_cpu_runtime::set_host_pause(Some(pause_active_recompiled_thread));
    fn64_cpu_runtime::set_mmio_hooks_self_reporting(Some(read_raw_mmio), Some(write_raw_mmio));
    fn64_cpu_runtime::set_rcp_interrupt_line(super::runners::guest_rcp_interrupt_line());
    fn64_cpu_runtime::set_held_thread_switch(super::runners::host_held_thread_switch());
    fn64_cpu_runtime::set_write_observer(Some(record_executable_and_renderer_write));

    let rdram_addr = rdram as usize;
    let boot_return_pc = boot_context.gprs[31] as u32;
    let initial_rcp_interrupt_mask = crate::live_saved_rcp_interrupt_mask();
    with_executor(|exec| {
        exec.restore_cp0_clock(
            boot_context.cp0.registers[9] as u32,
            boot_context.cp0.registers[11] as u32,
            boot_context.cp0.registers[13] & CpuInterruptLine::TIMER.cause_bit() as u64 != 0,
        );
        exec.create_thread_with_saved_rcp_interrupt_mask(
            thread_id,
            priority,
            initial_rcp_interrupt_mask,
            move |yielder, first_input| {
                let rdram_ptr = rdram_addr as *mut u8;
                with_active_yielder(thread_id, rdram_ptr, yielder, || {
                    crate::guest_crash::guest_boundary("recompiled_guest", || {
                        let _ = first_input;
                        // SAFETY: the boot host guarantees this one allocation
                        // outlives every executor coroutine.
                        let bytes = unsafe { std::slice::from_raw_parts_mut(rdram_ptr, rdram_len) };
                        let mut mem = Rdram::new(bytes);
                        let mut ctx = RsContext::new();
                        ctx.initialize_invalid_tlb_entries();
                        ctx.restore_boot_context(&boot_context)
                            .unwrap_or_else(|error| {
                                panic!("restoring block-lane BootContext: {error}")
                            });
                        // IPL3 enters the ROM header with `jalr`, so a normal return
                        // targets the captured `$ra` in SP DMEM rather than the
                        // synthetic sentinel used for later OSThreads. That return
                        // terminates the bootstrap coroutine; IPL3 is outside the
                        // game AOT pack and must not be admitted as guest game code.
                        ctx.set_thread_return_pc(Some(boot_return_pc));
                        run_block_program(&live, entry, &mut ctx, &mut mem);
                    });
                });
            },
        );
        exec.start_thread(thread_id);
    });
}

/// Whether HostKernel created the running thread and schedules it.
pub(super) fn host_schedules_running_thread() -> bool {
    crate::ACTIVE_THREAD_ID
        .with(|active| active.get())
        .is_some_and(|thread| with_host(|host| host.thread_handle_vrams.contains_key(&thread)))
}

pub(super) fn park_host_scheduled_exception(
    canonical_live: Option<&CanonicalLiveBlockProgramV1>,
    fault: CpuFault,
    ctx: &mut RsContext,
    mem: &Rdram<'_>,
) -> bool {
    let CpuFaultKind::Exception { exception, .. } = fault.kind else {
        return false;
    };
    let host_scheduled = host_schedules_running_thread();
    if crate::diag_env::diag_env_present("FN64_PROFILE_EXCEPTIONS") {
        let active = crate::ACTIVE_THREAD_ID.with(|active| active.get());
        let handles = with_host(|host| host.thread_handle_vrams.clone());
        eprintln!(
            "[fn64-exception-profile] exception={exception:?} fault={fault:?} ra={:#x} sp={:#x} active={active:?} thread_handles={handles:?} host_scheduled={host_scheduled}",
            ctx.r_u64(31),
            ctx.r_u64(29)
        );
    }
    if !host_scheduled {
        return false;
    }

    super::enter_guest_exception(fault, ctx, mem).unwrap_or_else(|| {
        unreachable!("typed Exception fault must enter architectural exception state")
    });
    // Public libultra event numbering: BREAK is 10 and FAULT is 12. Missing
    // registration is valid for these synchronous events; the current thread
    // still stops, while a registered debugger/fault manager receives its
    // configured message through the executor's single queue path.
    let event = if exception == CpuException::Breakpoint {
        10
    } else {
        12
    };
    with_executor(|executor| {
        executor.inject_optional_os_event(event);
    });
    if let Some(live) = canonical_live {
        live.publish_parked_fault(fault, ctx);
    }
    let resumed = crate::suspend_active_coroutine(fn64_runtime::Yield::StopSelf);
    fn64_runtime::record_unsupported_event(
        fn64_runtime::UnsupportedSubsystem::Recompiler,
        "recompiler.cpu.fault-context-resume",
        format!(
            "faulted guest thread was explicitly restarted after {exception:?} with {resumed:?}; resuming a saved fault context is not implemented"
        ),
        Some(fn64_runtime::Cycles::new(crate::sim_time())),
        fn64_runtime::UnsupportedDisposition::LoudTrap,
    );
    panic!(
        "faulted guest thread was explicitly restarted after {exception:?} with {resumed:?}; \
         resuming a saved fault context is not implemented"
    );
}
