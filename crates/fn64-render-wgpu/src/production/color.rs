use super::convert::{prepare_scheduled_raw_triangle_strip, prepare_scheduled_texrect_strip};
use super::*;

mod strip_census;
use strip_census::StripEvent;

#[cfg(test)]
thread_local! {
    static DISABLE_STRIP_PARALLEL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static STRIP_PARTICIPANTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STRIP_PARALLEL_BAND_DRAINS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn with_strip_parallel_disabled<R>(body: impl FnOnce() -> R) -> R {
    let previous = DISABLE_STRIP_PARALLEL.with(|cell| cell.replace(true));
    let result = body();
    DISABLE_STRIP_PARALLEL.with(|cell| cell.set(previous));
    result
}

#[cfg(test)]
pub(super) fn strip_parallel_band_drains() -> u64 {
    STRIP_PARALLEL_BAND_DRAINS.with(std::cell::Cell::get)
}

#[inline]
fn strip_parallel_disabled_for_test() -> bool {
    #[cfg(test)]
    {
        DISABLE_STRIP_PARALLEL.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Which color-target-writing command one entry of the ordered accumulation
/// schedule names, paired with its index into the plan's own per-kind list.
///
/// Deliberately carries only the *index*, never the command payload: the
/// payload is read back out of `collector.plan` at execution time so this
/// schedule cannot become a second, drifting copy of the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ColorCommandKind {
    Fill(usize),
    Texrect(usize),
    /// A flat raw triangle that declared a per-scanline write run. Indexes
    /// `plan.raw_triangle_commands`, which holds only the triangles that
    /// declared one.
    RawTriangle(usize),
}

/// **Which TMEM image this packet's texrects sample, chosen once per packet
/// by the packet's own load count -- never a fallback.**
///
/// The RDP's TMEM is durable across submissions. A texrect samples whatever
/// is in TMEM at its own stream position, which is:
///
/// - [`Self::Pending`] -- this packet's own staged loads, when the packet
///   carries at least one. **Not one image for the whole packet:** the
///   variant carries the per-load prefix snapshots alongside the sealed
///   transaction, and each texrect is served the prefix taken after the
///   last load BEFORE its own stream position. A texrect that precedes
///   every load in its packet reads no prefix at all and falls to durable
///   committed TMEM, because that is what TMEM holds at that position.
/// - [`Self::Committed`] -- the coordinator's durable [`PhysicalTmemState`],
///   when the packet carries **zero** loads. There is no proposal to
///   observe, and the durable state is not "stale": it is precisely the
///   result of every load an earlier packet already published, which is the
///   only thing the hardware's TMEM could contain.
///
/// The two are not interchangeable and the choice is not a heuristic. A
/// packet with loads must **not** read `Committed`, because the coordinator
/// has not published this packet's own loads yet and the texrect would miss
/// texels the wire stream placed before it -- the defect commit `3a1a6a73`
/// measured as `TMEM_SAMPLE_STATUS_INVALID_BYTE`. A packet without loads
/// must not read a `Pending` image, because none exists.
///
/// **This is deliberately not a fallback for a missing pending image.** The
/// selection is made from `plan.loads.is_empty()` -- a fact about the wire
/// stream -- before any staging runs, not from a `None` observed after
/// staging failed. A `None` where a pending image was expected stays a
/// named refusal.
pub(super) enum TexrectTmemSource<'a> {
    Pending {
        pending: &'a crate::tmem::PendingTmemTransaction,
        /// TMEM as of each of this packet's loads, keyed by the load's own
        /// stream command index, in stream order.
        prefixes: &'a [(u32, crate::tmem::TmemPrefixSnapshot)],
    },
    Committed(&'a PhysicalTmemState),
}

pub(super) struct ComputeRasterReplacementPlan {
    pub(super) dispatches: Vec<ComputeRasterDispatch>,
    pub(super) declared: Vec<ResourceAccess>,
    pub(super) claimed: TargetRectangle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskComputeAdmissionRefusal {
    MixedColorCommands,
    TargetFormat,
    Untextured,
    AffineTexture,
    Depth,
    CycleType([u32; 4]),
    ProgramBits([u32; 4]),
    PriorCoverageUnavailable([u32; 4]),
    EmptyAccesses,
    AccessMode,
    AccessPurpose,
    AccessRegion,
    AccessOutsideTarget,
    TriangleScissor,
    CommandOrder,
    EmptyDispatch,
    NoDispatches,
    /// An earlier member of the same compute segment wrote an overlapping
    /// target, whose bytes exist only after the segment completes.
    SupersededTargetInSegment,
}

impl From<ComputeRasterAdmissionRefusal> for TaskComputeAdmissionRefusal {
    fn from(reason: ComputeRasterAdmissionRefusal) -> Self {
        match reason {
            ComputeRasterAdmissionRefusal::TargetFormat => Self::TargetFormat,
            ComputeRasterAdmissionRefusal::Untextured => Self::Untextured,
            ComputeRasterAdmissionRefusal::AffineTexture => Self::AffineTexture,
            ComputeRasterAdmissionRefusal::Depth => Self::Depth,
            ComputeRasterAdmissionRefusal::CycleType(words) => Self::CycleType(words),
            ComputeRasterAdmissionRefusal::ProgramBits(words) => Self::ProgramBits(words),
            ComputeRasterAdmissionRefusal::PriorCoverageUnavailable(words) => {
                Self::PriorCoverageUnavailable(words)
            }
            ComputeRasterAdmissionRefusal::EmptyAccesses => Self::EmptyAccesses,
            ComputeRasterAdmissionRefusal::AccessMode => Self::AccessMode,
            ComputeRasterAdmissionRefusal::AccessPurpose => Self::AccessPurpose,
            ComputeRasterAdmissionRefusal::AccessRegion => Self::AccessRegion,
            ComputeRasterAdmissionRefusal::AccessOutsideTarget => Self::AccessOutsideTarget,
            ComputeRasterAdmissionRefusal::TriangleScissor => Self::TriangleScissor,
            ComputeRasterAdmissionRefusal::CommandOrder => Self::CommandOrder,
        }
    }
}

pub(super) enum ComputeRasterReplacementAdmission {
    Admitted(ComputeRasterReplacementPlan),
    Refused(TaskComputeAdmissionRefusal),
}

pub(super) fn compute_replacement_target_pixels(
    plan: &ComputeRasterReplacementPlan,
    key: ColorTargetKey,
    target_width: u32,
) -> Result<u32, WgpuRawDpcExecutionError> {
    plan.dispatches.iter().try_fold(0u32, |count, dispatch| {
        let accesses: Vec<_> = dispatch
            .batch
            .draws()
            .iter()
            .flat_map(ComputeRasterDrawAdmission::accesses)
            .copied()
            .collect();
        let first_triangle_index = dispatch
            .batch
            .draws()
            .first()
            .expect("a sealed compute dispatch has an admitted draw")
            .triangle_index();
        let claimed = claimed_rectangle_from_accesses(key, &accesses, first_triangle_index)?;
        let column_count = if compute_column_bounds_enabled() {
            let first = claimed.x() & !1;
            let limit = claimed
                .x()
                .checked_add(claimed.width())
                .expect("claimed rectangle was checked when constructed")
                .checked_add(1)
                .map(|limit| limit & !1)
                .unwrap_or(target_width)
                .min(target_width);
            limit - first
        } else {
            target_width
        };
        let dispatch_pixels = column_count
            .checked_mul(claimed.height())
            .expect("bounded replacement dispatch target-pixel count fits u32");
        Ok(count
            .checked_add(dispatch_pixels)
            .expect("bounded replacement chain target-pixel count fits u32"))
    })
}

pub(super) fn retain_compute_replacement_draw<S: crate::TmemByteSource + ?Sized>(
    builder: &mut Option<ComputeRasterProbeBuilder>,
    dispatches: &mut Vec<ComputeRasterDispatch>,
    collector: &ExecutionCollector<'_>,
    candidate: &CandidateColorTarget,
    index: CommandIndex,
    tmem: &S,
) -> Result<Option<TaskComputeAdmissionRefusal>, WgpuRawDpcExecutionError> {
    if let Some(active) = builder.as_mut() {
        match active.push(collector, candidate, index, tmem)? {
            ComputeRasterProbePush::Admitted => return Ok(None),
            ComputeRasterProbePush::SplitDispatch => {}
            ComputeRasterProbePush::Refused(reason) => return Ok(Some(reason.into())),
        }
    }
    if let Some(previous) = builder.take() {
        let Some((dispatch, _)) = previous.finish_dispatch() else {
            return Ok(Some(TaskComputeAdmissionRefusal::EmptyDispatch));
        };
        dispatches.push(dispatch);
    }
    let mut next = ComputeRasterProbeBuilder::new(candidate, Vec::new());
    match next.push(collector, candidate, index, tmem)? {
        ComputeRasterProbePush::Admitted => {}
        ComputeRasterProbePush::SplitDispatch => {
            return Ok(Some(TaskComputeAdmissionRefusal::EmptyDispatch));
        }
        ComputeRasterProbePush::Refused(reason) => return Ok(Some(reason.into())),
    }
    *builder = Some(next);
    Ok(None)
}

pub(super) fn claimed_rectangle_from_accesses(
    key: ColorTargetKey,
    accesses: &[ResourceAccess],
    triangle_index: usize,
) -> Result<TargetRectangle, WgpuRawDpcExecutionError> {
    verify_accesses_inside(accesses, key)?;
    let base = key.address().get();
    let target_width = key.extent().width();
    let bytes_per_pixel = key.format().bytes_per_pixel();
    let mut claimed = None;
    for access in accesses {
        let fn64_render_ir::ResourceRegion::Rdram { range, .. } = access.region() else {
            return Err(WgpuRawDpcExecutionError::FillAccessRegionKind {
                access_index: access.operation().get(),
            });
        };
        let offset = range.start().get().checked_sub(base).ok_or(
            WgpuRawDpcExecutionError::FillAccessOutsideTarget {
                access_index: access.operation().get(),
            },
        )?;
        if offset % bytes_per_pixel != 0 || range.len() == 0 || range.len() % bytes_per_pixel != 0 {
            return Err(WgpuRawDpcExecutionError::FillAccessOutsideTarget {
                access_index: access.operation().get(),
            });
        }
        let first_pixel = offset / bytes_per_pixel;
        let x = first_pixel % target_width;
        let y = first_pixel / target_width;
        let width = range.len() / bytes_per_pixel;
        if x.checked_add(width)
            .is_none_or(|right| right > target_width)
        {
            return Err(WgpuRawDpcExecutionError::FillAccessOutsideTarget {
                access_index: access.operation().get(),
            });
        }
        claimed = Some(union_target_rectangle(
            TargetRectangle::try_new(x, y, width, 1)?,
            claimed,
        ));
    }
    claimed.ok_or(WgpuRawDpcExecutionError::RawTriangleDeclaredNoWrite { triangle_index })
}

pub(super) fn plan_compute_raster_replacement(
    collector: &ExecutionCollector<'_>,
    candidate: &CandidateColorTarget,
    schedule: &[(u32, ColorCommandKind)],
    tmem: &TexrectTmemSource<'_>,
) -> Result<ComputeRasterReplacementAdmission, WgpuRawDpcExecutionError> {
    if candidate.key().has_partial_row() {
        return Ok(ComputeRasterReplacementAdmission::Refused(
            TaskComputeAdmissionRefusal::AccessOutsideTarget,
        ));
    }
    if schedule
        .iter()
        .any(|(_, kind)| !matches!(kind, ColorCommandKind::RawTriangle(_)))
    {
        return Ok(ComputeRasterReplacementAdmission::Refused(
            TaskComputeAdmissionRefusal::MixedColorCommands,
        ));
    }
    let mut builder = None;
    let mut dispatches = Vec::new();
    for (_, kind) in schedule {
        let ColorCommandKind::RawTriangle(index) = *kind else {
            unreachable!("the all-raw-triangle preflight rejected every other command kind")
        };
        let index = CommandIndex::new(index);
        let command_index = collector.plan.raw_triangle_commands[index].command_index;
        let refusal = match tmem {
            TexrectTmemSource::Pending { pending, prefixes } => {
                match prefix_before(prefixes, command_index) {
                    Some(prefix) => retain_compute_replacement_draw(
                        &mut builder,
                        &mut dispatches,
                        collector,
                        candidate,
                        index,
                        &pending.prefix_image(prefix)?,
                    )?,
                    None => retain_compute_replacement_draw(
                        &mut builder,
                        &mut dispatches,
                        collector,
                        candidate,
                        index,
                        collector.physical,
                    )?,
                }
            }
            TexrectTmemSource::Committed(state) => retain_compute_replacement_draw(
                &mut builder,
                &mut dispatches,
                collector,
                candidate,
                index,
                *state,
            )?,
        };
        if let Some(reason) = refusal {
            return Ok(ComputeRasterReplacementAdmission::Refused(reason));
        }
    }
    if let Some(builder) = builder {
        let Some((dispatch, _)) = builder.finish_dispatch() else {
            return Ok(ComputeRasterReplacementAdmission::Refused(
                TaskComputeAdmissionRefusal::EmptyDispatch,
            ));
        };
        dispatches.push(dispatch);
    }
    if dispatches.is_empty() {
        return Ok(ComputeRasterReplacementAdmission::Refused(
            TaskComputeAdmissionRefusal::NoDispatches,
        ));
    }
    for draw in dispatches
        .iter()
        .flat_map(|dispatch| dispatch.batch.draws())
    {
        if let Err(reason) = draw.program().require_color_only_replacement() {
            return Ok(ComputeRasterReplacementAdmission::Refused(reason.into()));
        }
    }
    let declared: Vec<_> = dispatches
        .iter()
        .flat_map(|dispatch| dispatch.batch.draws())
        .flat_map(ComputeRasterDrawAdmission::accesses)
        .copied()
        .collect();
    let first_triangle_index = dispatches[0]
        .batch
        .draws()
        .first()
        .expect("a sealed compute dispatch has an admitted draw")
        .triangle_index();
    let claimed =
        claimed_rectangle_from_accesses(candidate.key(), &declared, first_triangle_index)?;
    Ok(ComputeRasterReplacementAdmission::Admitted(
        ComputeRasterReplacementPlan {
            dispatches,
            declared,
            claimed,
        },
    ))
}

/// **The N-command accumulation seam.**
///
/// Executes every admitted `FillRectangle` and `TextureRectangle` this
/// packet carried against one shared full-extent buffer, in the packet's
/// own command order, and returns the single staged token the composed
/// result publishes through.
///
/// ## Why one buffer and one candidate, not N of each
///
/// `begin_candidate` derives its generation from the registry, and this
/// staging path deliberately does not publish into the registry (that is
/// `publish_raw_dpc`'s job, after the guest commit). So a second
/// `begin_candidate` call would hand back the *same* generation as the
/// first, not a successor -- N candidates would be N copies of one
/// candidate, and N `admit_completed_initialization` calls would publish N
/// initializations of a single generation. One candidate is therefore not
/// an optimization; it is the only shape that does not forge a generation.
///
/// The buffer is threaded the same way for the same reason: each command
/// takes the accumulated buffer as its own `resident_bytes` and its
/// full-extent output *becomes* the accumulator for the next. That is what
/// makes a later command's pixels win an overlap and an earlier command's
/// pixels survive outside it -- the accumulation is the composition, not a
/// blend policy layered over it.
///
/// ## Order is derived, never chosen
///
/// The schedule is built by sorting on the `command_index` the decoder's
/// own stream walk assigned (`PlanCollector::command` increments it once
/// per wire command, and both `fills` and `texrect_commands` record it).
/// That index is the packet's command order by construction. It is a
/// *recovery* of the stream's order, not a policy: `merged_fill_and_tmem_
/// writes` independently re-derives the same order from the resource
/// journal to build the effect report, and the two agreeing is the
/// cross-check. Note the asymmetry that makes this real evidence rather
/// than a tautology -- the journal is `raw_dpc::push_access`'s `planned`
/// vector and the command index is `PlanCollector`'s own counter, two
/// separate walks of the same stream.
///
/// ## Digest staleness across N commands
///
/// A `CompletedWrite` claims "this range holds content with this digest".
/// With N commands writing one buffer at overlapping ranges, a digest
/// computed when its own command staged describes a buffer state that no
/// longer exists the moment any later command touches an overlapping byte
/// -- and `rsp_commit`'s `copy_committed_guest_writes` re-derives every
/// digest from the bytes before writing any of them and aborts the whole
/// copy on a mismatch. Measured: it did, naming write #0, when only the
/// two-command case was handled.
///
/// The fix is not per-command patching but a single rule: **every write's
/// digest is computed once, against the final composed buffer, after the
/// last command has run.** Each command contributes only its *accesses*
/// (the journal's fact, never re-derived) during the loop; the digests are
/// all filled in together at the end, so no write can carry a digest from
/// an intermediate state. A per-command recomputation would be O(N^2) and,
/// worse, would still be stale for every write except the last.
pub(super) fn stage_color_commands(
    collector: &mut ExecutionCollector<'_>,
    packet: &WorkloadPacket,
    tmem: TexrectTmemSource<'_>,
) -> Result<Option<StagedFill>, WgpuRawDpcExecutionError> {
    // The ordered schedule, recovered from the decoder's own per-command
    // stream index. `sort_by_key` on that index is not a sort *policy*: the
    // index IS the stream position, so this recovers an interleaving the
    // decoder already fixed rather than imposing one. Stable, so two
    // entries that somehow shared an index would keep their relative plan
    // order rather than being silently transposed.
    let cpu_phase_attributed = collector.task_cpu_phase_census.is_some()
        && ordered_depth_free_acff_triangle_member(collector);
    let plan = &collector.plan;
    let schedule = task_cpu_phase_census::timed(
        collector.task_cpu_phase_census.as_deref_mut(),
        cpu_phase_attributed,
        task_cpu_phase_census::Phase::ScheduleDecodeRowPrepRaster,
        || {
            let mut schedule: Vec<(u32, ColorCommandKind)> =
                plan.fills
                    .iter()
                    .enumerate()
                    .map(|(index, (command_index, ..))| {
                        (*command_index, ColorCommandKind::Fill(index))
                    })
                    .chain(plan.texrect_commands.iter().enumerate().map(
                        |(index, (_, _, _, command_index, _, _, _, _))| {
                            (*command_index, ColorCommandKind::Texrect(index))
                        },
                    ))
                    .chain(plan.raw_triangle_commands.iter().enumerate().map(
                        |(index, scheduled)| {
                            (
                                scheduled.command_index,
                                ColorCommandKind::RawTriangle(index),
                            )
                        },
                    ))
                    .collect();
            schedule.sort_by_key(|(command_index, _)| *command_index);
            schedule
        },
    );
    if schedule.is_empty() {
        return Ok(None);
    }

    // Partition the stream-ordered schedule into contiguous runs sharing the
    // same command-position `SetColorImage` and `FullSync` epoch (e.g. Z-buffer
    // clear followed by color-buffer clear + draws, or draws separated by an
    // intermediate `FullSync`). Single-target packets stay a 1-run fast path.
    type ColorRun = ((ColorImage, usize), Vec<(u32, ColorCommandKind)>);
    let mut runs: Vec<ColorRun> = Vec::new();
    for entry @ (command_index, kind) in schedule {
        let image = command_color_image(&collector.plan, kind)
            .ok_or(WgpuRawDpcExecutionError::NoStagedColorImage)?;
        let full_sync_epoch = collector
            .plan
            .full_sync_sites
            .partition_point(|(sync_index, _)| *sync_index < command_index);
        let run_key = (image, full_sync_epoch);
        if let Some((last_key, last_run)) = runs.last_mut() {
            if *last_key == run_key {
                last_run.push(entry);
                continue;
            }
        }
        runs.push((run_key, vec![entry]));
    }
    let ((final_image, _), schedule) =
        runs.pop().expect("non-empty schedule produces at least one run");
    // Flush any active ordered CPU color accumulator BEFORE staging prior
    // target runs so `stage_prior_target_run` observes the exact latest
    // resident generation and bytes committed by earlier members in the same
    // task batch.
    if !runs.is_empty() {
        if let Some(batch) = collector.ordered_cpu_color_batch.as_deref_mut() {
            if batch.tail.is_some() {
                batch.flush(
                    collector
                        .color_targets
                        .as_mut()
                        .expect("an ordered CPU accumulator implies a registry"),
                )?;
            }
        }
    }
    if collector.defer_compute_replacement {
        if !runs.is_empty() {
            // Deferred compute replacement commits a single target per member
            // and drops `prior_targets`; multi-target packets (including
            // intra-packet aliased A -> B) must run on the ordered CPU path.
            return Err(WgpuRawDpcExecutionError::TaskBatchComputeNotAdmitted {
                ordinal: collector.ordinal,
                reason: TaskComputeAdmissionRefusal::SupersededTargetInSegment,
            });
        }
    }
    let mut prior_targets: Vec<InitializedCandidateColorTarget> = Vec::new();
    let mut prior_target_write_counts: Vec<usize> = Vec::new();
    let mut prior_guest_writes = Vec::new();
    let mut depth_workspace = PacketDepthWorkspace {
        seeds: collector.reads.depth_seeds(),
        ..Default::default()
    };
    let mut packet_prior_batch = (!runs.is_empty()).then(ColorTargetExecutionBatch::new);
    for ((run_image, _), run_schedule) in runs {
        StripEvent::PriorDraws.record(run_schedule.len() as u64);
        let run_key = color_target_key_for_image(collector, packet, run_image)?;
        materialize_gpu_overlapping_into_registry(collector, run_key.range())?;
        materialize_cpu_depth_sources(collector, run_key, &run_schedule)?;
        let batch = packet_prior_batch
            .as_mut()
            .expect("non-empty prior runs constructed packet_prior_batch");
        if let Some((initialized, guest_writes)) = stage_prior_target_run(
            collector,
            packet,
            &tmem,
            run_image,
            &run_schedule,
            batch,
            &prior_targets,
            &prior_target_write_counts,
            &prior_guest_writes,
            &mut depth_workspace,
        )? {
            depth_workspace.sync_color_write(
                initialized.key(),
                initialized.device_bytes().device_bytes(),
                &guest_writes,
            );
            prior_target_write_counts.push(guest_writes.len());
            prior_targets.push(initialized);
            prior_guest_writes.extend(guest_writes);
        }
    }

    StripEvent::FinalDraws.record(schedule.len() as u64);
    let key = color_target_key_for_image(collector, packet, final_image)?;
    if collector.defer_compute_replacement {
        let registry = collector
            .color_targets
            .as_ref()
            .expect("color_target_key populates the registry");
        let batch = collector
            .color_execution_batch
            .as_deref()
            .expect("deferred compute execution requires a task color planner");
        let (preview, task_input) = batch.preview_candidate(registry, key)?;
        if let TaskColorInput::SupersededInTask { .. } = task_input {
            // The superseding member's bytes exist only once this compute
            // segment completes; the ordered CPU retry sees them.
            return Err(WgpuRawDpcExecutionError::TaskBatchComputeNotAdmitted {
                ordinal: collector.ordinal,
                reason: TaskComputeAdmissionRefusal::SupersededTargetInSegment,
            });
        }
        let plan = match plan_compute_raster_replacement(collector, &preview, &schedule, &tmem)? {
            ComputeRasterReplacementAdmission::Admitted(plan) => plan,
            ComputeRasterReplacementAdmission::Refused(reason) => {
                return Err(WgpuRawDpcExecutionError::TaskBatchComputeNotAdmitted {
                    ordinal: collector.ordinal,
                    reason,
                });
            }
        };
        let program_attribution = compute_program_attribution_from_ids(
            plan.dispatches
                .iter()
                .flat_map(|dispatch| dispatch.batch.draws())
                .map(|draw| draw.program().shader_id()),
        );

        // Exact admission completed without mutating the generation planner.
        // Reserve only now. No other operation can interleave between preview
        // and reservation because both values are held inside this exclusive
        // execution borrow.
        materialize_gpu_overlapping_into_registry(collector, key.range())?;
        let registry = collector
            .color_targets
            .as_ref()
            .expect("color_target_key populates the registry");
        let (candidate, reserved_input) = collector
            .color_execution_batch
            .as_deref_mut()
            .expect("the previewed task color planner remains present")
            .begin_candidate(registry, key)?;
        assert_eq!(candidate, preview);
        assert_eq!(reserved_input, task_input);

        let initial_bytes = match task_input {
            TaskColorInput::DurableRegistry => {
                if let Some(resident) = registry.residents().iter().find(|resident| {
                    resident.key() == key && Some(resident.generation()) == candidate.predecessor()
                }) {
                    resident
                        .try_device_bytes()
                        .map(|bytes| bytes.device_bytes().to_vec())
                } else if candidate.predecessor().is_none() {
                    Some(
                        resolve_transaction_seed_bytes(
                            &collector.plan,
                            &collector.reads,
                            collector.earlier_task_writes,
                            Some(registry),
                            PriorTargetRuns {
                                targets: &prior_targets,
                                write_counts: &prior_target_write_counts,
                                writes: &prior_guest_writes,
                            },
                            key,
                            &schedule,
                        )?
                        .ok_or(crate::targets::TexrectExecutionError::MissingSeedBytes { key })?,
                    )
                } else {
                    return Err(
                        crate::targets::TexrectExecutionError::MissingResidentBytes { key }.into(),
                    );
                }
            }
            TaskColorInput::PriorTaskCheckpoint => None,
            TaskColorInput::SupersededInTask { .. } => {
                unreachable!("a superseded compute candidate was refused before reservation")
            }
        };
        collector.deferred_compute = Some(DeferredComputeColor {
            candidate,
            plan,
            program_attribution,
            initial_bytes,
        });
        return Ok(None);
    }

    let wants_depth = collector.plan.triangles.iter().any(|planned| {
        matches!(
            planned.draw.other_mode.cycle_type(),
            CycleType::OneCycle | CycleType::TwoCycle
        ) && (planned.draw.other_mode.depth_compare_enabled()
            || planned.draw.other_mode.depth_update_enabled())
    }) || collector.plan.fills.iter().any(|(_, _, mode, ..)| {
        matches!(mode.cycle_type(), CycleType::OneCycle | CycleType::TwoCycle)
            && (mode.depth_compare_enabled() || mode.depth_update_enabled())
    });
    // Track exact 3-bit coverage across every CPU color command (Fill, Texrect,
    // and depth-free or depth-enabled RawTriangle) so `RdramHiddenCoverage`
    // stays coherent for VI silhouette AA and divot filtering. Keep
    // `ordered_cpu_eligible` narrowed to the depth-free all-RawTriangle batch
    // fast path.
    let ordered_cpu_eligible = !wants_depth
        && schedule
            .iter()
            .all(|(_, command)| matches!(command, ColorCommandKind::RawTriangle(_)))
        && !collector.compute_replacement_enabled
        && prior_targets.is_empty();

    let mut ordered_seed: Option<(Vec<u8>, ColorCoverageState)> = None;
    let (candidate, task_input) = task_cpu_phase_census::timed(
        collector.task_cpu_phase_census.as_deref_mut(),
        cpu_phase_attributed,
        task_cpu_phase_census::Phase::CandidateSeedCopy,
        || -> Result<_, WgpuRawDpcExecutionError> {
            Ok(match collector.ordered_cpu_color_batch.as_deref_mut() {
                Some(batch) if ordered_cpu_eligible => {
                    let registry = collector
                        .color_targets
                        .as_mut()
                        .expect("color_target_key populates the registry");
                    let (candidate, input) = batch.begin_member(registry, key)?;
                    ordered_seed = match input {
                        OrderedMemberInput::TailAccumulator(accumulator) => Some(accumulator),
                        OrderedMemberInput::GuestSeed => resolve_transaction_seed_bytes(
                            &collector.plan,
                            &collector.reads,
                            collector.earlier_task_writes,
                            Some(registry),
                            PriorTargetRuns::NONE,
                            key,
                            &schedule,
                        )?
                        .map(|bytes| (bytes, ColorCoverageState::unknown(key.extent()))),
                        OrderedMemberInput::DurableResident => None,
                    };
                    (candidate, None)
                }
                Some(batch) => {
                    if batch.tail.is_some() {
                        batch.flush(
                            collector
                                .color_targets
                                .as_mut()
                                .expect("an ordered CPU accumulator implies a registry"),
                        )?;
                    }
                    let registry = collector
                        .color_targets
                        .as_ref()
                        .expect("color_target_key populates the registry");
                    if let Some(prior_batch) = packet_prior_batch.as_mut() {
                        let (candidate, _) = prior_batch.begin_candidate(registry, key)?;
                        (candidate, None)
                    } else {
                        (registry.begin_candidate(key)?, None)
                    }
                }
                None => match collector.color_execution_batch.as_deref_mut() {
                    Some(batch) => {
                        let registry = collector
                            .color_targets
                            .as_ref()
                            .expect("color_target_key populates the registry");
                        let (candidate, input) = batch.begin_candidate(registry, key)?;
                        (candidate, Some(input))
                    }
                    None => {
                        let registry = collector
                            .color_targets
                            .as_ref()
                            .expect("color_target_key populates the registry");
                        if let Some(prior_batch) = packet_prior_batch.as_mut() {
                            let (candidate, _) = prior_batch.begin_candidate(registry, key)?;
                            (candidate, None)
                        } else {
                            (registry.begin_candidate(key)?, None)
                        }
                    }
                },
            })
        },
    )?;

    let replacement = if collector.compute_replacement_enabled {
        let admission_started = Instant::now();
        let replacement =
            match plan_compute_raster_replacement(collector, &candidate, &schedule, &tmem)? {
                ComputeRasterReplacementAdmission::Admitted(plan) => Some(plan),
                ComputeRasterReplacementAdmission::Refused(_) => None,
            }
            .map(|plan| -> Result<_, WgpuRawDpcExecutionError> {
                let target_pixels = compute_replacement_target_pixels(
                    &plan,
                    key,
                    candidate.key().extent().width(),
                )?;
                Ok((plan, target_pixels))
            })
            .transpose()?;
        replacement
            .filter(|(_, pixels)| {
                compute_raster_replacement_admitted(*pixels, compute_raster_min_target_pixels())
            })
            .map(|(plan, pixels)| (plan, pixels, admission_started.elapsed()))
    } else {
        None
    };

    // The accumulator. Seeded from the exact generation this candidate
    // chains from (a prior run of this packet or the resident), or, for a
    // candidate with no predecessor, from guest memory plus this
    // transaction's earlier writes. Left `None` when neither exists --
    // exactly the distinction `execute_fill_rectangle` already draws, and
    // deliberately NOT flattened to a zero buffer here, which would
    // fabricate content for a resident whose bytes failed to thread.
    let prior_runs = PriorTargetRuns {
        targets: &prior_targets,
        write_counts: &prior_target_write_counts,
        writes: &prior_guest_writes,
    };

    // Fast path for live GPU-resident RDP rasterization when the target surface
    // is already coherent on GPU (e.g. packet 2..N on the same framebuffer in
    // `DeferredGpuResident` mode): avoid touching or materializing host bytes
    // unless GPU execution declines and falls back to CPU.
    let try_gpu_rdp_raster = key.format() != crate::ColorTargetFormat::Index8
        && collector.rdp_raster_session.is_some()
        && replacement.is_none()
        && !collector.collect_compute_probe
        && collector.ordered_cpu_color_batch.is_none()
        // An earlier Z writer publishes after this draw executes. Merge a
        // color clear through the shadow so that publication cannot evict it.
        && !collector.task_gpu_coherence.as_deref().is_some_and(|task| {
            task.has_depth_overlapping(key.range())
        })
        // The same order holds inside a packet: its earlier runs' Z publishes
        // after this run's color.
        && !depth_workspace.has_update_overlapping(key.range())
        && !schedule.is_empty();
    let prior_touched_color = prior_targets.iter().any(|p| p.key() == key);
    let gpu_color_coherent = try_gpu_rdp_raster
        && !prior_touched_color
        && collector.rdp_raster_session.as_deref().is_some_and(|s| {
            s.is_color_coherent_with(key, candidate.predecessor())
                || collector.task_gpu_coherence.as_deref().is_some_and(|coh| {
                    coh.is_color_coherent(
                        key,
                        candidate.predecessor(),
                        s.current_color_surface_gen(key),
                    )
                })
        });

    // Publishing this color write evicts every overlapping depth attachment.
    // One that was drawn since its last readback is the only copy of that Z.
    if gpu_color_coherent
        && collector
            .rdp_raster_session
            .as_deref()
            .is_some_and(|session| !session.dirty_z_keys_overlapping(key.range()).is_empty())
    {
        materialize_gpu_overlapping_into_registry(collector, key.range())?;
    }

    if gpu_color_coherent {
        if let Some(outcome) = try_execute_schedule_on_gpu_rdp_raster(
            collector,
            &candidate,
            key,
            &schedule,
            &tmem,
            GpuColorSeedSource::ReuseResident,
            &prior_targets,
            &prior_target_write_counts,
            &prior_guest_writes,
            &mut depth_workspace,
        )? {
            return finish_gpu_rdp_schedule_outcome(
                collector.submission,
                candidate,
                key,
                outcome,
                prior_targets,
                prior_target_write_counts,
                prior_guest_writes,
                depth_workspace,
            );
        }
    }

    // Any path below needs host-materialized seed bytes from `ColorTargetRegistry`
    // (either for initial GPU upload, CPU fallback, or compute probe/replacement).
    // Lazily materialize any overlapping dirty GPU surfaces into the registry first.
    materialize_gpu_overlapping_into_registry(collector, key.range())?;

    // Fast path for standalone CPU texrect schedules chaining onto a durable
    // host-materialized resident: rasterize only the touched scanline band
    // `[seg_y0..seg_y1)` and publish via `PendingColorPublication::Sparse` so
    // small UI/sprite DPC packets on large (e.g. 640x480) targets avoid
    // cloning the entire framebuffer and coverage plane on every submission.
    if ordered_seed.is_none()
        && prior_targets.is_empty()
        && replacement.is_none()
        && !collector.collect_compute_probe
        && collector.ordered_cpu_color_batch.is_none()
        && collector.earlier_task_writes.is_none()
        && collector.task_gpu_coherence.is_none()
        && !wants_depth
        && !key.has_partial_row()
        && key.format() != crate::ColorTargetFormat::Index8
        && !schedule.is_empty()
        && schedule
            .iter()
            .all(|&(_, kind)| matches!(kind, ColorCommandKind::Texrect(_)))
    {
        match try_execute_sparse_resident_texrect_strip(
            collector,
            &candidate,
            key,
            &schedule,
            &tmem,
        )? {
            SparseStripOutcome::Fallback => {}
            SparseStripOutcome::Empty => return Ok(None),
            SparseStripOutcome::Ready {
                claimed,
                strip_y0,
                strip_bytes,
                strip_coverage,
                accesses,
            } => {
                StripEvent::SparseDraws.record(schedule.len() as u64);
                let (checkpoint, guest_writes) = candidate
                    .admit_sparse_strip_checkpoint(
                        claimed,
                        strip_y0,
                        &strip_bytes,
                        &strip_coverage,
                        &accesses,
                    )?;
                return Ok(Some(StagedFill {
                    prior_targets,
                    prior_target_write_counts,
                    staged_depths: depth_workspace.into_staged(),
                    color: PendingColorPublication::Sparse(checkpoint),
                    guest_writes,
                    prepared_sparse_checkpoint: None,
                    cpu_phase_attributed: false,
                    execution_backend: ColorExecutionBackend::Cpu,
                }));
            }
        }
    }

    let (mut accumulated, mut ordered_coverage) = task_cpu_phase_census::timed(
        collector.task_cpu_phase_census.as_deref_mut(),
        cpu_phase_attributed,
        task_cpu_phase_census::Phase::CandidateSeedCopy,
        || {
            let registry = collector
                .color_targets
                .as_ref()
                .expect("color_target_key populates the registry");
            let chained = || {
                chained_target_seed(
                    registry,
                    prior_runs.targets,
                    &candidate,
                    task_input == Some(TaskColorInput::PriorTaskCheckpoint),
                )
            };
            if replacement.is_none() {
                let seed = ordered_seed.or_else(chained);
                let seed = match seed {
                    Some(found) => Some(found),
                    None if candidate.predecessor().is_none() => resolve_transaction_seed_bytes(
                        &collector.plan,
                        &collector.reads,
                        collector.earlier_task_writes,
                        Some(registry),
                        prior_runs,
                        key,
                        &schedule,
                    )?
                    .map(|bytes| (bytes, ColorCoverageState::unknown(candidate.key().extent()))),
                    None => None,
                };
                match seed {
                    Some((bytes, mut coverage)) => {
                        coverage.reconcile_unknown_from_hidden(
                            || {
                                resolve_transaction_hidden_coverage(
                                    registry,
                                    collector.earlier_task_writes,
                                    prior_runs,
                                )
                            },
                            key,
                            &bytes,
                        );
                        Ok::<_, WgpuRawDpcExecutionError>((Some(bytes), Some(coverage)))
                    }
                    None => Ok((
                        None,
                        Some(ColorCoverageState::unknown(candidate.key().extent())),
                    )),
                }
            } else {
                let bytes = ordered_seed.or_else(chained).map(|(bytes, _)| bytes);
                let bytes = match bytes {
                    Some(found) => Some(found),
                    None if candidate.predecessor().is_none() => resolve_transaction_seed_bytes(
                        &collector.plan,
                        &collector.reads,
                        collector.earlier_task_writes,
                        Some(registry),
                        prior_runs,
                        key,
                        &schedule,
                    )?,
                    None => None,
                };
                Ok((bytes, None))
            }
        },
    )?;

    if let Some((plan, target_pixels, admission_elapsed)) = replacement {
        let initial = accumulated
            .take()
            .ok_or_else(|| missing_target_bytes_error(&candidate))?;
        let pipeline = collector
            .compute_replacement_pipeline
            .as_deref_mut()
            .ok_or(WgpuRawDpcExecutionError::TriangleDrawBeforeCreate)?;
        let dispatches: Vec<_> = plan
            .dispatches
            .iter()
            .map(|dispatch| {
                let accesses: Vec<_> = dispatch
                    .batch
                    .draws()
                    .iter()
                    .flat_map(ComputeRasterDrawAdmission::accesses)
                    .copied()
                    .collect();
                let first_triangle_index = dispatch
                    .batch
                    .draws()
                    .first()
                    .expect("a sealed compute dispatch has an admitted draw")
                    .triangle_index();
                let claimed =
                    claimed_rectangle_from_accesses(key, &accesses, first_triangle_index)?;
                let target_width = candidate.key().extent().width();
                let (first_column, column_count) = if compute_column_bounds_enabled() {
                    let first = claimed.x() & !1;
                    let limit = claimed
                        .x()
                        .checked_add(claimed.width())
                        .expect("claimed rectangle was checked when constructed")
                        .checked_add(1)
                        .map(|limit| limit & !1)
                        .unwrap_or(target_width)
                        .min(target_width);
                    (first, limit - first)
                } else {
                    (0, target_width)
                };
                Ok(ComputeHotColorDispatch {
                    triangles: &dispatch.triangles,
                    tmem: &dispatch.tmem,
                    tile: dispatch.tile,
                    first_row: claimed.y(),
                    row_count: claimed.height(),
                    first_column,
                    column_count,
                })
            })
            .collect::<Result<_, WgpuRawDpcExecutionError>>()?;
        let extent = plan.dispatches[0].extent;
        let started = Instant::now();
        let output = pipeline
            .compute_triangle_hot_color_chain(extent, &initial, &dispatches)
            .map_err(WgpuRawDpcExecutionError::TriangleDraw)?;
        let elapsed = started.elapsed();
        let draw_count = plan.dispatches.iter().try_fold(0u32, |count, dispatch| {
            count.checked_add(u32::try_from(dispatch.batch.draws().len()).ok()?)
        });
        let draw_count = draw_count.expect("bounded raw-DPC replacement draw count fits u32");
        let batch_count = u32::try_from(plan.dispatches.len())
            .expect("bounded raw-DPC replacement batch count fits u32");
        let effects_started = Instant::now();
        let device_bytes = crate::DeviceColorBytes::new_for_fill(
            key,
            candidate.generation(),
            key.format(),
            output,
        )?;
        let completed = CompletedColorTargetWrite::new_for_fill(
            key,
            candidate.generation(),
            key.range(),
            plan.claimed,
            device_bytes,
            None,
        );
        let final_writes = fill_completed_writes(
            key,
            completed.device_bytes(),
            &plan.declared,
        )?;
        depth_workspace.sync_color_write(
            key,
            completed.device_bytes().device_bytes(),
            &final_writes,
        );
        let mut guest_writes = prior_guest_writes;
        guest_writes.extend(final_writes);
        let initialized = candidate.admit_completed_initialization(completed)?;
        let effects_elapsed = effects_started.elapsed();
        collector.compute_replacement_receipt = Some(ComputeRasterProbeReceipt {
            submission_count: 1,
            batch_count,
            draw_count,
            target_pixels,
            admission_elapsed,
            elapsed,
            effects_elapsed,
        });
        return Ok(Some(StagedFill {
            prior_targets,
            prior_target_write_counts,
            staged_depths: depth_workspace.into_staged(),
            color: PendingColorPublication::Full(initialized),
            guest_writes,
            prepared_sparse_checkpoint: None,
            cpu_phase_attributed: false,
            execution_backend: ColorExecutionBackend::Cpu,
        }));
    }

    // Default live GPU-resident RDP compute tile rasterizer routing (initial
    // surface upload or re-seed path when `gpu_color_coherent` was false above).
    if try_gpu_rdp_raster && !gpu_color_coherent {
        if let Some(outcome) = try_execute_schedule_on_gpu_rdp_raster(
            collector,
            &candidate,
            key,
            &schedule,
            &tmem,
            GpuColorSeedSource::HostSeed {
                accumulated: accumulated.as_deref(),
                ordered_coverage: ordered_coverage.as_ref(),
            },
            &prior_targets,
            &prior_target_write_counts,
            &prior_guest_writes,
            &mut depth_workspace,
        )? {
            return finish_gpu_rdp_schedule_outcome(
                collector.submission,
                candidate,
                key,
                outcome,
                prior_targets,
                prior_target_write_counts,
                prior_guest_writes,
                depth_workspace,
            );
        }
    }

    if wants_depth {
        materialize_cpu_depth_sources(collector, key, &schedule)?;
    }

    // Accesses only, in schedule order. Digests are deliberately absent
    // until the loop ends -- see this function's own doc on staleness.
    let mut declared: Vec<ResourceAccess> = Vec::new();
    let mut claimed: Option<TargetRectangle> = None;
    let mut last_completed: Option<CompletedColorTargetWrite> = None;

    let move_accumulator = move_color_accumulator_enabled();
    let own_command_input = own_color_command_input_enabled();
    let strips = strip_schedule_enabled(collector, own_command_input, move_accumulator);
    let mut compute_probe_builder = None;
    let schedule_started = task_cpu_phase_census::started(
        collector.task_cpu_phase_census.as_deref(),
        cpu_phase_attributed,
    );
    StripEvent::FinalCpuDraws.record(schedule.len() as u64);
    let mut schedule_index = 0;
    while schedule_index < schedule.len() {
        if strips {
            if let Some(segment) = strip_segment(
                collector,
                key,
                &schedule[schedule_index..],
                accumulated.is_some(),
            ) {
                raw_dpc_execute_census::timed(
                    raw_dpc_execute_census::Phase::ColorTriangle,
                    || {
                        stage_strip_parallel_segment(
                            collector,
                            &candidate,
                            &segment,
                            &tmem,
                            &mut accumulated,
                            &mut ordered_coverage,
                            &mut depth_workspace,
                            prior_runs,
                            &mut claimed,
                            &mut declared,
                        )
                    },
                )?;
                last_completed = None;
                schedule_index += segment.commands.len();
                continue;
            }
        }
        let (_, kind) = schedule[schedule_index];
        let kind = &kind;
        if compute_probe_builder.is_some() && !matches!(*kind, ColorCommandKind::RawTriangle(_)) {
            let expected = accumulated
                .as_deref()
                .expect("an active compute batch has resident CPU output");
            flush_compute_probe(
                &mut compute_probe_builder,
                collector.ordinal,
                expected,
                &mut collector.compute_probes,
            );
        }
        let color_phase = match *kind {
            ColorCommandKind::Fill(_) => raw_dpc_execute_census::Phase::ColorFill,
            ColorCommandKind::Texrect(_) => raw_dpc_execute_census::Phase::ColorTexrect,
            ColorCommandKind::RawTriangle(_) => raw_dpc_execute_census::Phase::ColorTriangle,
        };
        let outcome = raw_dpc_execute_census::timed(
            color_phase,
            || -> Result<_, WgpuRawDpcExecutionError> {
                Ok(match *kind {
                    ColorCommandKind::Fill(index) => {
                        let mut cloned;
                        let mut cloned_cov;
                        let (input, cov_input) = if own_command_input {
                            (&mut accumulated, &mut ordered_coverage)
                        } else {
                            cloned = accumulated.clone();
                            cloned_cov = ordered_coverage.clone();
                            (&mut cloned, &mut cloned_cov)
                        };
                        let mode = collector.plan.fills[index].2;
                        let z_addr = collector.plan.fills[index].9;
                        let required_rows = fill_visible_bottom(collector, index, key.extent());
                        let registry = collector
                            .color_targets
                            .as_ref()
                            .expect("color_target_key populates the registry");
                        let depth_cells = depth_workspace.bind_for_mode(
                            mode,
                            z_addr,
                            index,
                            key,
                            required_rows,
                            DepthSources {
                                registry,
                                prior: PriorTargetRuns {
                                    targets: &prior_targets,
                                    write_counts: &prior_target_write_counts,
                                    writes: &prior_guest_writes,
                                },
                            },
                        )?;
                        execute_scheduled_fill(
                            collector,
                            &candidate,
                            index,
                            input,
                            cov_input,
                            depth_cells,
                        )?
                    }
                    ColorCommandKind::Texrect(index) => {
                        let mut cloned;
                        let mut cloned_cov;
                        let (input, cov_input) = if own_command_input {
                            if accumulated.is_none() {
                                return Err(missing_target_bytes_error(&candidate).into());
                            }
                            (&mut accumulated, &mut ordered_coverage)
                        } else {
                            cloned = Some(
                                accumulated
                                    .as_ref()
                                    .ok_or_else(|| missing_target_bytes_error(&candidate))?
                                    .clone(),
                            );
                            cloned_cov = ordered_coverage.clone();
                            (&mut cloned, &mut cloned_cov)
                        };
                        let (_, triangle_index, _, command_index, _, _, _, z_addr) =
                            collector.plan.texrect_commands[index];
                        let mode = collector.plan.triangles[triangle_index].draw.other_mode;
                        let required_rows = texrect_visible_bottom(collector, index, key.extent());
                        let registry = collector
                            .color_targets
                            .as_ref()
                            .expect("color_target_key populates the registry");
                        let depth_cells = depth_workspace.bind_for_mode(
                            mode,
                            z_addr,
                            triangle_index,
                            key,
                            required_rows,
                            DepthSources {
                                registry,
                                prior: PriorTargetRuns {
                                    targets: &prior_targets,
                                    write_counts: &prior_target_write_counts,
                                    writes: &prior_guest_writes,
                                },
                            },
                        )?;
                        match tmem {
                            TexrectTmemSource::Pending { pending, prefixes } => {
                                match prefix_before(prefixes, command_index) {
                                    Some(prefix) => execute_scheduled_texrect(
                                        collector,
                                        &candidate,
                                        &pending.prefix_image(prefix)?,
                                        true,
                                        index,
                                        input,
                                        cov_input,
                                        claimed,
                                        depth_cells,
                                    )?,
                                    None => execute_scheduled_texrect(
                                        collector,
                                        &candidate,
                                        collector.physical,
                                        false,
                                        index,
                                        input,
                                        cov_input,
                                        claimed,
                                        depth_cells,
                                    )?,
                                }
                            }
                            TexrectTmemSource::Committed(state) => execute_scheduled_texrect(
                                collector, &candidate, state, false, index, input, cov_input,
                                claimed, depth_cells,
                            )?,
                        }
                    }
                    ColorCommandKind::RawTriangle(index) => {
                        let index = CommandIndex::new(index);
                        let resident = color_command_input_for_candidate(
                            &mut accumulated,
                            own_command_input,
                            &candidate,
                        )?;
                        let command_coverage = if own_command_input {
                            ordered_coverage.take()
                        } else {
                            ordered_coverage.clone()
                        };
                        let scheduled = &collector.plan.raw_triangle_commands[index];
                        let command_index = scheduled.command_index;
                        let registry = collector
                            .color_targets
                            .as_ref()
                            .expect("color_target_key populates the registry");
                        let depth_cells = depth_workspace.bind(
                            &collector.plan,
                            scheduled,
                            key,
                            DepthSources {
                                registry,
                                prior: PriorTargetRuns {
                                    targets: &prior_targets,
                                    write_counts: &prior_target_write_counts,
                                    writes: &prior_guest_writes,
                                },
                            },
                        )?;
                        let drawn = match tmem {
                            TexrectTmemSource::Pending { pending, prefixes } => {
                                match prefix_before(prefixes, command_index) {
                                    Some(prefix) => {
                                        let image = pending.prefix_image(prefix)?;
                                        if collector.collect_compute_probe {
                                            if let Some(previous) = retain_compute_probe_draw(
                                                &mut compute_probe_builder,
                                                collector,
                                                &candidate,
                                                index,
                                                &image,
                                                resident.as_ref(),
                                            )? {
                                                push_finished_compute_probe(
                                                    previous,
                                                    collector.ordinal,
                                                    resident.as_ref(),
                                                    &mut collector.compute_probes,
                                                );
                                            }
                                        }
                                        execute_scheduled_raw_triangle(
                                            collector,
                                            &candidate,
                                            index,
                                            resident,
                                            &image,
                                            true,
                                            depth_cells,
                                            command_coverage,
                                        )?
                                    }
                                    // No load precedes this triangle in its own
                                    // packet, so TMEM holds exactly what an earlier
                                    // packet published -- durable committed state,
                                    // read through the same one sampler. The absence
                                    // of a preceding load IS the stream fact that
                                    // makes committed correct; it is not a fallback.
                                    None => {
                                        if collector.collect_compute_probe {
                                            if let Some(previous) = retain_compute_probe_draw(
                                                &mut compute_probe_builder,
                                                collector,
                                                &candidate,
                                                index,
                                                collector.physical,
                                                resident.as_ref(),
                                            )? {
                                                push_finished_compute_probe(
                                                    previous,
                                                    collector.ordinal,
                                                    resident.as_ref(),
                                                    &mut collector.compute_probes,
                                                );
                                            }
                                        }
                                        execute_scheduled_raw_triangle(
                                            collector,
                                            &candidate,
                                            index,
                                            resident,
                                            collector.physical,
                                            false,
                                            depth_cells,
                                            command_coverage,
                                        )?
                                    }
                                }
                            }
                            TexrectTmemSource::Committed(state) => {
                                if collector.collect_compute_probe {
                                    if let Some(previous) = retain_compute_probe_draw(
                                        &mut compute_probe_builder,
                                        collector,
                                        &candidate,
                                        index,
                                        state,
                                        resident.as_ref(),
                                    )? {
                                        push_finished_compute_probe(
                                            previous,
                                            collector.ordinal,
                                            resident.as_ref(),
                                            &mut collector.compute_probes,
                                        );
                                    }
                                }
                                execute_scheduled_raw_triangle(
                                    collector,
                                    &candidate,
                                    index,
                                    resident,
                                    state,
                                    false,
                                    depth_cells,
                                    command_coverage,
                                )?
                            }
                        };
                        crate::PrimitiveClip::Visible(drawn)
                    }
                })
            },
        )?;
        let crate::PrimitiveClip::Visible((completed, accesses)) = outcome else {
            if schedule_index + 1 == schedule.len() {
                if let Some(expected) = accumulated.as_deref() {
                    flush_compute_probe(
                        &mut compute_probe_builder,
                        collector.ordinal,
                        expected,
                        &mut collector.compute_probes,
                    );
                }
            }
            schedule_index += 1;
            continue;
        };
        if schedule_index + 1 == schedule.len() {
            flush_compute_probe(
                &mut compute_probe_builder,
                collector.ordinal,
                completed.device_bytes().device_bytes(),
                &mut collector.compute_probes,
            );
        }
        claimed = Some(union_target_rectangle(completed.rectangle(), claimed));
        declared.extend(accesses);
        if move_accumulator {
            if schedule_index + 1 == schedule.len() {
                last_completed = Some(completed);
            } else {
                let (bytes, coverage) = completed.into_task_accumulator();
                accumulated = Some(bytes);
                ordered_coverage = Some(coverage);
            }
        } else {
            accumulated = Some(completed.device_bytes().device_bytes().to_vec());
            ordered_coverage = Some(completed.coverage().clone());
            last_completed = Some(completed);
        }
        schedule_index += 1;
    }
    task_cpu_phase_census::record_started(
        collector.task_cpu_phase_census.as_deref_mut(),
        task_cpu_phase_census::Phase::ScheduleDecodeRowPrepRaster,
        schedule_started,
    );

    if last_completed.is_none() {
        let Some(final_claimed) = claimed else {
            if let Some(last_prior) = prior_targets.pop() {
                let _ = prior_target_write_counts.pop();
                return Ok(Some(StagedFill {
                    prior_targets,
                    prior_target_write_counts,
                    staged_depths: depth_workspace.into_staged(),
                    color: PendingColorPublication::Full(last_prior),
                    guest_writes: prior_guest_writes,
                    prepared_sparse_checkpoint: None,
                    cpu_phase_attributed: false,
                    execution_backend: ColorExecutionBackend::Cpu,
                }));
            }
            return Ok(None);
        };
        let bytes = accumulated.expect("drawn command populated accumulated bytes");
        let device_bytes = crate::DeviceColorBytes::new_for_fill(
            key,
            candidate.generation(),
            key.format(),
            bytes,
        )?;
        last_completed = Some(CompletedColorTargetWrite::new_for_fill(
            key,
            candidate.generation(),
            key.range(),
            final_claimed,
            device_bytes,
            ordered_coverage,
        ));
    }

    raw_dpc_execute_census::timed(
        raw_dpc_execute_census::Phase::ColorFinalize,
        || -> Result<_, WgpuRawDpcExecutionError> {
            let completed = last_completed.expect("a non-empty schedule ran at least one command");
            // **Every digest, computed once, against the final buffer.** No write
            // in this list can describe an intermediate state, because none of them
            // existed until now -- `declared` carried only accesses through the
            // loop, and this is the single call that turns them into digests.
            //
            // `fill_completed_writes` is the existing per-access digest derivation,
            // reused rather than duplicated: what changed with N commands is *when*
            // it is called (once, at the end) and over *which* buffer (the composed
            // one), not how a digest is derived from an access.
            // The claimed rectangle is the union of every command's own, which is
            // what `admit_completed_initialization` reads to decide whether a
            // brand-new target is fully initialized. Reporting one command's
            // rectangle would understate what N proved.
            let completed = completed.with_claimed_rectangle(
                claimed.expect("a non-empty schedule claimed at least one rectangle"),
            );
            let mut initialized = candidate.admit_completed_initialization(completed)?;
            let (final_guest_writes, prepared_sparse_checkpoint) = if fused_sparse_checkpoint_enabled()
                && collector
                    .ordered_cpu_color_batch
                    .as_deref()
                    .is_some_and(|batch| batch.active.is_some())
            {
                let (checkpoint, writes) =
                    initialized.sparse_checkpoint_from_accesses(&declared)?;
                (writes, Some(checkpoint))
            } else {
                let writes = fill_completed_writes(key, initialized.device_bytes(), &declared)?;
                initialized.prevalidate_hidden_for_writes(&writes)?;
                (writes, None)
            };
            depth_workspace.sync_color_write(
                key,
                initialized.device_bytes().device_bytes(),
                &final_guest_writes,
            );
            let mut guest_writes = prior_guest_writes;
            guest_writes.extend(final_guest_writes);
            Ok(Some(StagedFill {
                prior_targets,
                prior_target_write_counts,
                staged_depths: depth_workspace.into_staged(),
                color: PendingColorPublication::Full(initialized),
                guest_writes,
                prepared_sparse_checkpoint,
                cpu_phase_attributed,
                execution_backend: ColorExecutionBackend::Cpu,
            }))
        },
    )
}

#[derive(Clone, Copy)]
enum SegmentTmemImage<'a> {
    Pending(crate::tmem::PendingTmemPrefixImage<'a>),
    Committed(&'a PhysicalTmemState),
}

impl crate::TmemByteSource for SegmentTmemImage<'_> {
    #[inline]
    fn snapshot(&self) -> crate::TmemSnapshotIdentity {
        match self {
            Self::Pending(image) => image.snapshot(),
            Self::Committed(state) => state.snapshot(),
        }
    }

    #[inline]
    fn valid_byte(&self, address: u16) -> Option<u8> {
        match self {
            Self::Pending(image) => image.valid_byte(address),
            Self::Committed(state) => state.valid_byte(address),
        }
    }
}

enum PreparedSegmentDraw<'a> {
    RawTriangle(crate::targets::PreparedRawTriangleStrip<SegmentTmemImage<'a>>),
    Texrect(crate::targets::PreparedTexrectStrip<SegmentTmemImage<'a>>),
}

impl PreparedSegmentDraw<'_> {
    #[inline]
    fn rectangle(&self) -> TargetRectangle {
        match self {
            Self::RawTriangle(tri) => tri.rectangle(),
            Self::Texrect(rect) => rect.drawn(),
        }
    }

    #[inline]
    fn uses_depth(&self) -> bool {
        match self {
            Self::RawTriangle(tri) => tri.uses_depth(),
            Self::Texrect(rect) => rect.uses_depth(),
        }
    }

    #[inline]
    fn writes_depth(&self) -> bool {
        match self {
            Self::RawTriangle(tri) => tri.writes_depth(),
            Self::Texrect(rect) => rect.writes_depth(),
        }
    }

    #[inline]
    fn raster_strip(
        &self,
        strip_bytes: &mut [u8],
        strip_coverage: Option<&mut [u8]>,
        strip_depth: Option<crate::targets::DepthCells<'_>>,
        strip_y0: u32,
        strip_y1: u32,
    ) -> Result<(), crate::targets::TexrectExecutionError> {
        match self {
            Self::RawTriangle(tri) => {
                tri.raster_strip(strip_bytes, strip_coverage, strip_depth, strip_y0, strip_y1)
            }
            Self::Texrect(rect) => {
                rect.raster_strip(strip_bytes, strip_coverage, strip_depth, strip_y0, strip_y1)
            }
        }
    }
}

enum SparseStripOutcome {
    Fallback,
    Empty,
    Ready {
        claimed: TargetRectangle,
        strip_y0: u32,
        strip_bytes: Vec<u8>,
        strip_coverage: Vec<u8>,
        accesses: Vec<ResourceAccess>,
    },
}

fn try_execute_sparse_resident_texrect_strip(
    collector: &ExecutionCollector<'_>,
    candidate: &CandidateColorTarget,
    key: ColorTargetKey,
    schedule: &[(u32, ColorCommandKind)],
    tmem: &TexrectTmemSource<'_>,
) -> Result<SparseStripOutcome, WgpuRawDpcExecutionError> {
    if crate::targets::force_exact_stepping()
        || crate::combiner::census::enabled()
        || crate::targets::draw_census_enabled()
        || crate::targets::texrect_timing_census_enabled()
    {
        return Ok(SparseStripOutcome::Fallback);
    }
    let Some(predecessor) = candidate.predecessor() else {
        return Ok(SparseStripOutcome::Fallback);
    };
    let registry = collector
        .color_targets
        .as_ref()
        .expect("color_target_key populates the registry");
    let Some(resident) = registry
        .residents()
        .iter()
        .find(|resident| resident.key() == key && resident.generation() == predecessor)
    else {
        return Ok(SparseStripOutcome::Fallback);
    };
    let (Some(res_bytes), Some(res_cov)) = (resident.try_device_bytes(), resident.try_coverage())
    else {
        return Ok(SparseStripOutcome::Fallback);
    };
    if res_cov.unknown_cells() != 0 {
        return Ok(SparseStripOutcome::Fallback);
    }

    let mut prepared = Vec::with_capacity(schedule.len());
    let mut accesses = Vec::new();
    let mut seg_y0 = u32::MAX;
    let mut seg_y1 = 0u32;
    let mut claimed: Option<TargetRectangle> = None;

    for &(_, kind) in schedule {
        let ColorCommandKind::Texrect(index) = kind else {
            return Ok(SparseStripOutcome::Fallback);
        };
        let (_, _, _, command_index, ..) = collector.plan.texrect_commands[index];
        let (image, expect_proposed) = match tmem {
            TexrectTmemSource::Pending { pending, prefixes } => {
                match prefix_before(prefixes, command_index) {
                    Some(prefix) => (SegmentTmemImage::Pending(pending.prefix_image(prefix)?), true),
                    None => (SegmentTmemImage::Committed(collector.physical), false),
                }
            }
            TexrectTmemSource::Committed(state) => (SegmentTmemImage::Committed(*state), false),
        };
        let outcome = prepare_scheduled_texrect_strip(
            collector,
            candidate,
            image,
            expect_proposed,
            index,
            false,
        )?;
        if let crate::PrimitiveClip::Visible((strip_rect, cmd_accesses)) = outcome {
            let (y0, y1) = strip_rect.y_bounds();
            seg_y0 = seg_y0.min(y0);
            seg_y1 = seg_y1.max(y1);
            claimed = Some(union_target_rectangle(strip_rect.drawn(), claimed));
            accesses.extend(cmd_accesses);
            prepared.push(strip_rect);
        }
    }

    if prepared.is_empty() || seg_y0 >= seg_y1 {
        return Ok(SparseStripOutcome::Empty);
    }
    let Some(final_claimed) = claimed else {
        return Ok(SparseStripOutcome::Empty);
    };

    let extent = key.extent();
    let bpp = key.format().bytes_per_pixel() as usize;
    let row_pixels = extent.width() as usize;
    let row_bytes = row_pixels * bpp;
    let byte_start = (seg_y0 as usize) * row_bytes;
    let byte_end = (seg_y1 as usize) * row_bytes;
    let pix_start = (seg_y0 as usize) * row_pixels;
    let pix_end = (seg_y1 as usize) * row_pixels;

    let mut strip_bytes = res_bytes.device_bytes()[byte_start..byte_end].to_vec();
    let mut strip_coverage = res_cov.cells()[pix_start..pix_end].to_vec();

    for draw in &prepared {
        draw.raster_strip(
            &mut strip_bytes,
            Some(&mut strip_coverage),
            None,
            seg_y0,
            seg_y1,
        )?;
    }

    Ok(SparseStripOutcome::Ready {
        claimed: final_claimed,
        strip_y0: seg_y0,
        strip_bytes,
        strip_coverage,
        accesses,
    })
}

fn strip_schedule_enabled(
    collector: &ExecutionCollector<'_>,
    own_command_input: bool,
    move_accumulator: bool,
) -> bool {
    let reason = if !crate::targets::parallel_raster_enabled() || strip_parallel_disabled_for_test() {
        StripEvent::Disabled
    } else if crate::targets::force_exact_stepping() {
        StripEvent::ExactStepping
    } else if crate::combiner::census::enabled() {
        StripEvent::CombinerCensus
    } else if crate::targets::draw_census_enabled() {
        StripEvent::DrawCensus
    } else if crate::targets::texrect_timing_census_enabled() {
        StripEvent::TexrectCensus
    } else if collector.collect_compute_probe {
        StripEvent::ComputeProbe
    } else if !own_command_input {
        StripEvent::BorrowedInput
    } else if !move_accumulator {
        StripEvent::ClonedAccumulator
    } else {
        return true;
    };
    reason.record(1);
    false
}

struct StripSegment<'a> {
    commands: &'a [(u32, ColorCommandKind)],
    depth: Option<(u32, crate::targets::ColorTargetExtent)>,
}

/// The caller has already split at SetColorImage changes and FullSync.
/// A segment never outlives that run's candidate or its ordered depth workspace.
fn strip_segment<'a>(
    collector: &ExecutionCollector<'_>,
    key: ColorTargetKey,
    schedule: &'a [(u32, ColorCommandKind)],
    seeded: bool,
) -> Option<StripSegment<'a>> {
    if !seeded {
        StripEvent::Unseeded.record(1);
        return None;
    }
    if key.has_partial_row() {
        StripEvent::PartialColorRow.record(1);
        return None;
    }
    let mut depth = None;
    let mut len = 0;
    for &(_, kind) in schedule {
        if let Err(reason) = can_join_strip_segment(collector, key, kind, &mut depth) {
            // A boundary command will be reconsidered at the next segment.
            // Count a Z switch here and an ineligible draw only at its own turn.
            if len == 0 || reason == StripEvent::SwitchZ {
                reason.record(1);
            }
            break;
        }
        len += 1;
    }
    if len < 2 {
        if len == 1 {
            StripEvent::Singleton.record(1);
        }
        return None;
    }
    Some(StripSegment { commands: &schedule[..len], depth })
}

fn can_join_strip_segment(
    collector: &ExecutionCollector<'_>,
    key: ColorTargetKey,
    kind: ColorCommandKind,
    depth: &mut Option<(u32, crate::targets::ColorTargetExtent)>,
) -> Result<(), StripEvent> {
    let (mode, z_addr, required_rows) = match kind {
        ColorCommandKind::Fill(_) => return Err(StripEvent::Fill),
        ColorCommandKind::RawTriangle(index) => {
            let scheduled = &collector.plan.raw_triangle_commands[CommandIndex::new(index)];
            let mode = collector.plan.triangles[scheduled.triangle_index]
                .draw
                .other_mode;
            (mode, scheduled.z_image_address, None)
        }
        ColorCommandKind::Texrect(index) => {
            let (_, triangle_index, _, _, _, _, _, z_addr) = collector.plan.texrect_commands[index];
            let mode = collector.plan.triangles[triangle_index].draw.other_mode;
            let required_rows = texrect_visible_bottom(collector, index, key.extent());
            (mode, z_addr, required_rows)
        }
    };
    let mode_wants_depth =
        matches!(mode.cycle_type(), CycleType::OneCycle | CycleType::TwoCycle)
            && (mode.depth_compare_enabled() || mode.depth_update_enabled());
    if !mode_wants_depth {
        return Ok(());
    }
    // On thin 1-/2-cycle texrects (e.g. ulx=1, lrx=4), the stored viewport is
    // empty (`Some(0)`) while the planned viewport `(x+1)>>2` is 1px wide, and
    // sequential `bind_for_mode` skips depth binding. Refuse joining so the
    // sequential path handles it identically without an unbound or mismatched Z.
    if required_rows == Some(0) {
        return Err(StripEvent::EmptyZRect);
    }
    let z_addr = z_addr.ok_or(StripEvent::MissingZ)?;
    if let Some((existing, _)) = *depth {
        return if existing == z_addr { Ok(()) } else { Err(StripEvent::SwitchZ) };
    }
    let extent = crate::targets::resident_depth_extent(z_addr, key.extent(), key.address().layout())
        .ok_or(StripEvent::InvalidZ)?;
    *depth = Some((z_addr, extent));
    Ok(())
}

/// DepthCells::read/store model unmapped Z as zero/discard. A band receives
/// only its resident prefix, possibly empty, still indexed at the color stride.
fn take_depth_prefix<'a>(
    remaining: &mut crate::targets::DepthCells<'a>,
    pixels: usize,
) -> crate::targets::DepthCells<'a> {
    use crate::targets::DepthCells;
    let len = pixels.min(remaining.len());
    match remaining {
        DepthCells::ReadWrite(cells) => {
            let (head, tail) = std::mem::take(cells).split_at_mut(len);
            *cells = tail;
            DepthCells::ReadWrite(head)
        }
        DepthCells::ReadOnly(cells) => {
            let (head, tail) = cells.split_at(len);
            *cells = tail;
            DepthCells::ReadOnly(head)
        }
    }
}

/// Executes a contiguous run of `RawTriangle` and `Texrect` commands sharing
/// one color target and at most one Z image by splitting the
/// active scanline span into disjoint horizontal strips drained across
/// [`crate::targets::band_pool`]. Every command runs in exact stream order
/// within each strip, preserving bit-identical color, coverage, and depth
/// output with zero cross-row dependencies.
#[allow(clippy::too_many_arguments)]
fn stage_strip_parallel_segment(
    collector: &ExecutionCollector<'_>,
    candidate: &CandidateColorTarget,
    segment: &StripSegment<'_>,
    tmem: &TexrectTmemSource<'_>,
    accumulated: &mut Option<Vec<u8>>,
    ordered_coverage: &mut Option<ColorCoverageState>,
    depth_workspace: &mut PacketDepthWorkspace,
    prior: PriorTargetRuns<'_>,
    claimed: &mut Option<TargetRectangle>,
    declared: &mut Vec<ResourceAccess>,
) -> Result<(), WgpuRawDpcExecutionError> {
    let key = candidate.key();
    let format = key.format();
    let extent = key.extent();
    let bytes_per_pixel = format.bytes_per_pixel() as usize;
    let full_len = (extent.pixels() as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or(crate::targets::TargetError::PixelBufferLengthOverflow {
            pixels: extent.pixels() as usize,
            bytes_per_pixel: format.bytes_per_pixel(),
        })
        .map_err(crate::targets::TexrectExecutionError::from)?;
    let bytes = accumulated
        .as_mut()
        .ok_or_else(|| missing_target_bytes_error(candidate))?;
    if bytes.len() != full_len {
        return Err(crate::targets::TexrectExecutionError::from(
            crate::targets::TargetError::CompletedByteLengthMismatch {
                key,
                generation: candidate.generation(),
                expected: full_len,
                actual: bytes.len(),
            },
        )
        .into());
    }

    let mut prepared: Vec<PreparedSegmentDraw<'_>> = Vec::with_capacity(segment.commands.len());
    let mut segment_accesses: Vec<ResourceAccess> = Vec::new();
    let mut seg_y0 = u32::MAX;
    let mut seg_y1 = 0u32;
    let mut total_pixels = 0u64;

    for &(_, kind) in segment.commands {
        match kind {
            ColorCommandKind::RawTriangle(index) => {
                let index = CommandIndex::new(index);
                let scheduled = &collector.plan.raw_triangle_commands[index];
                let command_index = scheduled.command_index;
                let mode = collector.plan.triangles[scheduled.triangle_index]
                    .draw
                    .other_mode;
                let uses_depth =
                    matches!(mode.cycle_type(), CycleType::OneCycle | CycleType::TwoCycle)
                        && (mode.depth_compare_enabled() || mode.depth_update_enabled());
                let (image, expect_proposed) = match tmem {
                    TexrectTmemSource::Pending { pending, prefixes } => {
                        match prefix_before(prefixes, command_index) {
                            Some(prefix) => {
                                (SegmentTmemImage::Pending(pending.prefix_image(prefix)?), true)
                            }
                            None => (SegmentTmemImage::Committed(collector.physical), false),
                        }
                    }
                    TexrectTmemSource::Committed(state) => {
                        (SegmentTmemImage::Committed(*state), false)
                    }
                };
                let (strip_tri, accesses) = prepare_scheduled_raw_triangle_strip(
                    collector,
                    candidate,
                    index,
                    image,
                    expect_proposed,
                    uses_depth,
                )?;
                let (y0, y1) = strip_tri.y_bounds();
                seg_y0 = seg_y0.min(y0);
                seg_y1 = seg_y1.max(y1);
                total_pixels += strip_tri.declared_pixels();
                segment_accesses.extend(accesses);
                prepared.push(PreparedSegmentDraw::RawTriangle(strip_tri));
            }
            ColorCommandKind::Texrect(index) => {
                let (_, triangle_index, _, command_index, ..) =
                    collector.plan.texrect_commands[index];
                let mode = collector.plan.triangles[triangle_index].draw.other_mode;
                let uses_depth =
                    matches!(mode.cycle_type(), CycleType::OneCycle | CycleType::TwoCycle)
                        && (mode.depth_compare_enabled() || mode.depth_update_enabled());
                let (image, expect_proposed) = match tmem {
                    TexrectTmemSource::Pending { pending, prefixes } => {
                        match prefix_before(prefixes, command_index) {
                            Some(prefix) => {
                                (SegmentTmemImage::Pending(pending.prefix_image(prefix)?), true)
                            }
                            None => (SegmentTmemImage::Committed(collector.physical), false),
                        }
                    }
                    TexrectTmemSource::Committed(state) => {
                        (SegmentTmemImage::Committed(*state), false)
                    }
                };
                let outcome = prepare_scheduled_texrect_strip(
                    collector,
                    candidate,
                    image,
                    expect_proposed,
                    index,
                    uses_depth,
                )?;
                if let crate::PrimitiveClip::Visible((strip_rect, accesses)) = outcome {
                    let (y0, y1) = strip_rect.y_bounds();
                    seg_y0 = seg_y0.min(y0);
                    seg_y1 = seg_y1.max(y1);
                    total_pixels += strip_rect.drawn_pixels();
                    segment_accesses.extend(accesses);
                    prepared.push(PreparedSegmentDraw::Texrect(strip_rect));
                }
            }
            ColorCommandKind::Fill(_) => {
                unreachable!("can_join_strip_segment excludes Fill commands")
            }
        }
    }

    if prepared.is_empty() || seg_y0 >= seg_y1 {
        return Ok(());
    }

    if let Some(cov) = ordered_coverage.as_mut() {
        assert_eq!(cov.len(), extent.pixels() as usize);
        cov.reconcile_unknown_visible(key, bytes);
    }

    let any_depth_write = prepared.iter().any(PreparedSegmentDraw::writes_depth);
    let any_depth_read = any_depth_write || prepared.iter().any(PreparedSegmentDraw::uses_depth);
    let registry = collector
        .color_targets
        .as_ref()
        .expect("color_target_key populates the registry");
    let depth_sources = DepthSources { registry, prior };
    let mut segment_depth = match (segment.depth, any_depth_write, any_depth_read) {
        (Some((addr, size)), true, _) => Some(crate::targets::DepthCells::ReadWrite(
            depth_workspace.update(addr, size, depth_sources),
        )),
        (Some((addr, size)), false, true) => Some(crate::targets::DepthCells::ReadOnly(
            depth_workspace.view(addr, size, depth_sources),
        )),
        _ => None,
    };

    let row_pixels = extent.width() as usize;
    let row_bytes = row_pixels * bytes_per_pixel;
    let active_rows = (seg_y1 - seg_y0) as usize;
    let active_bytes = &mut bytes[seg_y0 as usize * row_bytes..seg_y1 as usize * row_bytes];
    let mut active_cov = ordered_coverage
        .as_mut()
        .map(|cov| &mut cov.cells_mut()[seg_y0 as usize * row_pixels..seg_y1 as usize * row_pixels]);

    const MIN_STRIP_PARALLEL_PIXELS: u64 = 2_048;
    const MIN_STRIP_PARALLEL_ROWS: usize = 16;
    let run_strip = |strip_bytes: &mut [u8],
                     mut strip_cov: Option<&mut [u8]>,
                     mut strip_depth: Option<crate::targets::DepthCells<'_>>,
                     strip_y0: u32,
                     strip_y1: u32|
     -> Result<(), crate::targets::TexrectExecutionError> {
        for cmd in &prepared {
            let depth_reborrow = match strip_depth.as_mut() {
                Some(crate::targets::DepthCells::ReadWrite(cells)) => {
                    Some(crate::targets::DepthCells::ReadWrite(&mut **cells))
                }
                Some(crate::targets::DepthCells::ReadOnly(cells)) => {
                    Some(crate::targets::DepthCells::ReadOnly(*cells))
                }
                None => None,
            };
            cmd.raster_strip(
                strip_bytes,
                strip_cov.as_deref_mut(),
                depth_reborrow,
                strip_y0,
                strip_y1,
            )?;
        }
        Ok(())
    };

    if let Some(depth) = &mut segment_depth {
        take_depth_prefix(depth, seg_y0 as usize * row_pixels);
    }
    let mut next_depth = |rows: usize| {
        segment_depth.as_mut().map(|depth| take_depth_prefix(depth, rows * row_pixels))
    };

    if total_pixels < MIN_STRIP_PARALLEL_PIXELS || active_rows < MIN_STRIP_PARALLEL_ROWS {
        let reason = if total_pixels < MIN_STRIP_PARALLEL_PIXELS {
            StripEvent::TooFewPixels
        } else {
            StripEvent::TooFewRows
        };
        reason.record(prepared.len() as u64);
        StripEvent::InlinePixels.record(total_pixels);
        let active_depth = next_depth(active_rows);
        run_strip(active_bytes, active_cov, active_depth, seg_y0, seg_y1)?;
    } else {
        StripEvent::ParallelDraws.record(prepared.len() as u64);
        StripEvent::ParallelPixels.record(total_pixels);
        #[cfg(test)]
        STRIP_PARALLEL_BAND_DRAINS.with(|count| count.set(count.get() + 1));
        let strip_rows = if active_rows >= 80 {
            16
        } else {
            active_rows
                .div_ceil(crate::targets::band_pool::BAND_THREADS + 1)
                .max(4)
        };
        let mut cov_chunks = active_cov
            .as_deref_mut()
            .map(|cov| cov.chunks_mut(strip_rows * row_pixels));
        let bands = active_bytes
            .chunks_mut(strip_rows * row_bytes)
            .enumerate()
            .map(|(strip_idx, strip_bytes)| {
                let strip_y0 = seg_y0 + (strip_idx * strip_rows) as u32;
                let strip_row_count = (strip_bytes.len() / row_bytes) as u32;
                let strip_y1 = strip_y0 + strip_row_count;
                let strip_cov = cov_chunks
                    .as_mut()
                    .map(|chunks| chunks.next().expect("coverage chunks match color chunks"));
                let strip_depth = next_depth(strip_row_count as usize);
                (strip_bytes, strip_cov, strip_depth, strip_y0, strip_y1)
            });
        let timing = strip_census::BandTiming::start();
        #[cfg(test)]
        let participants = std::sync::Mutex::new(std::collections::HashSet::new());
        crate::targets::band_pool::drain(
            bands,
            |(strip_bytes, strip_cov, strip_depth, strip_y0, strip_y1)| {
                #[cfg(test)]
                participants.lock().unwrap().insert(std::thread::current().id());
                timing.measure(|| {
                    run_strip(strip_bytes, strip_cov, strip_depth, strip_y0, strip_y1)
                })
            },
        )?;
        #[cfg(test)]
        STRIP_PARTICIPANTS.set(participants.into_inner().unwrap().len());
    }

    for cmd in &prepared {
        *claimed = Some(union_target_rectangle(cmd.rectangle(), *claimed));
    }
    declared.extend(segment_accesses);
    Ok(())
}

pub(super) fn ordered_depth_free_acff_triangle_member(collector: &ExecutionCollector<'_>) -> bool {
    task_cpu_phase_shape(
        collector.ordered_cpu_color_batch.is_some(),
        collector.plan.draw.color_image.is_some_and(|image| {
            image.format() == crate::ImageFormat::Rgba && image.size() == crate::PixelSize::Bits16
        }),
        collector.plan.fills.len(),
        collector.plan.texrect_commands.len(),
        collector.plan.raw_triangle_commands.len(),
        collector.defer_compute_replacement,
        collector.compute_replacement_enabled,
    ) && collector
        .plan
        .raw_triangle_commands
        .iter()
        .all(|scheduled| {
            let draw = &collector.plan.triangles[scheduled.triangle_index].draw;
            task_cpu_phase_hot_program(
                draw.combine_params,
                draw.other_mode,
                scheduled
                    .decoded
                    .as_ref()
                    .is_ok_and(|triangle| triangle.flags().shaded()),
                scheduled
                    .decoded
                    .as_ref()
                    .is_ok_and(|triangle| triangle.flags().textured()),
            )
        })
}

pub(super) const fn task_cpu_phase_shape(
    ordered_batch: bool,
    rgba16_target: bool,
    fill_count: usize,
    texrect_count: usize,
    raw_triangle_count: usize,
    deferred_compute: bool,
    compute_replacement: bool,
) -> bool {
    ordered_batch
        && rgba16_target
        && fill_count == 0
        && texrect_count == 0
        && raw_triangle_count > 0
        && !deferred_compute
        && !compute_replacement
}

pub(super) const fn task_cpu_phase_hot_program(
    combine: CombineParams,
    other_mode: OtherMode,
    shaded: bool,
    textured: bool,
) -> bool {
    combine.low() == 0xfc15_fea3
        && combine.high() == 0xf00f_f23f
        && other_mode.high() == 0x0018_acff
        && other_mode.low() == 0x0f0a_7008
        && !other_mode.depth_compare_enabled()
        && !other_mode.depth_update_enabled()
        && shaded
        && textured
}

pub(super) fn move_color_accumulator_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_MOVE_COLOR_ACCUMULATOR") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_MOVE_COLOR_ACCUMULATOR must be exactly 0 or 1, got {value:?}")
            }
            None => true,
        },
    )
}

pub(super) fn fused_sparse_checkpoint_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    // Was `env_default_one`, deleted with the rest of the ad-hoc env layer in
    // task 2.2b. Spelled out here rather than reintroducing a helper: this is
    // the ONLY remaining default-on diagnostic in this crate, and the arms
    // below are the same ones `env_default_one` had.
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_FUSED_SPARSE_CHECKPOINT") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_FUSED_SPARSE_CHECKPOINT must be exactly 0 or 1, got {value:?}")
            }
            None => true,
        },
    )
}

pub(super) fn shared_copyback_payloads_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_RENDER_COPYBACK_PAYLOAD_SHARE") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_RENDER_COPYBACK_PAYLOAD_SHARE must be exactly 0 or 1, got {value:?}")
            }
            None => true,
        },
    )
}

pub(super) fn compute_column_bounds_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_COMPUTE_RASTER_COLUMN_BOUNDS") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_COMPUTE_RASTER_COLUMN_BOUNDS must be exactly 0 or 1, got {value:?}")
            }
            None => true,
        },
    )
}

pub(super) fn compute_raster_min_target_pixels() -> u32 {
    static MINIMUM: OnceLock<u32> = OnceLock::new();
    *MINIMUM.get_or_init(
        || match crate::diag_env::diag_env("FN64_COMPUTE_RASTER_MIN_TARGET_PIXELS") {
            Some(value) => value.parse::<u32>().unwrap_or_else(|error| {
                panic!(
                    "FN64_COMPUTE_RASTER_MIN_TARGET_PIXELS must be a decimal u32, got {value:?}: {error}"
                )
            }),
            None => 16_384,
        },
    )
}

pub(super) const fn compute_raster_replacement_admitted(target_pixels: u32, minimum: u32) -> bool {
    target_pixels >= minimum
}

pub(super) fn own_color_command_input_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_OWN_COLOR_COMMAND_INPUT") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_OWN_COLOR_COMMAND_INPUT must be exactly 0 or 1, got {value:?}")
            }
            None => true,
        },
    )
}

fn missing_target_bytes_error(
    candidate: &CandidateColorTarget,
) -> crate::targets::TexrectExecutionError {
    let key = candidate.key();
    if candidate.predecessor().is_some() {
        crate::targets::TexrectExecutionError::MissingResidentBytes { key }
    } else {
        crate::targets::TexrectExecutionError::MissingSeedBytes { key }
    }
}

pub(super) fn color_command_input_for_candidate<'a>(
    accumulated: &'a mut Option<Vec<u8>>,
    owned: bool,
    candidate: &CandidateColorTarget,
) -> Result<Cow<'a, [u8]>, crate::targets::TexrectExecutionError> {
    if owned {
        accumulated
            .take()
            .map(Cow::Owned)
            .ok_or_else(|| missing_target_bytes_error(candidate))
    } else {
        accumulated
            .as_deref()
            .map(Cow::Borrowed)
            .ok_or_else(|| missing_target_bytes_error(candidate))
    }
}

/// The TMEM prefix a command at `command_index` observes: the one taken
/// after the LAST load whose own stream position is strictly earlier.
///
/// Strictly earlier, never equal: a load and the texrect that samples it are
/// separate wire commands with separate indices, and an equal index would
/// mean one command was both, which the decoder cannot produce. `None` means
/// no load in this packet precedes the command, so it observes durable
/// committed TMEM instead.
///
/// `prefixes` is in stream order by construction (`stage_and_report` appends
/// one per load as it walks `plan.loads`, which the decoder filled in its
/// single stream walk), so the last qualifying entry is the latest one.
pub(super) fn prefix_before(
    prefixes: &[(u32, crate::tmem::TmemPrefixSnapshot)],
    command_index: u32,
) -> Option<&crate::tmem::TmemPrefixSnapshot> {
    prefix_index_before(prefixes, command_index).map(|index| &prefixes[index].1)
}

pub(super) fn prefix_index_before(
    prefixes: &[(u32, crate::tmem::TmemPrefixSnapshot)],
    command_index: u32,
) -> Option<usize> {
    prefixes.iter().rposition(|(load, _)| *load < command_index)
}

/// The smallest rectangle containing both, or `covered` alone when there is
/// no prior claim.
pub(super) fn union_target_rectangle(
    covered: TargetRectangle,
    prior: Option<TargetRectangle>,
) -> TargetRectangle {
    let Some(prior) = prior else {
        return covered;
    };
    let x = covered.x().min(prior.x());
    let y = covered.y().min(prior.y());
    let right = (covered.x() + covered.width()).max(prior.x() + prior.width());
    let bottom = (covered.y() + covered.height()).max(prior.y() + prior.height());
    TargetRectangle::try_new(x, y, right - x, bottom - y)
        .expect("a union of two in-bounds rectangles is in bounds")
}

/// This packet's color-target key, derived from the `SetColorImage`
/// current at the packet's stream position -- `PlanCollector`'s tracked
/// `draw.color_image`, which is seeded from `WgpuBackend`'s durable
/// `rdp_state` and updated by any `SetColorImage` this packet carries.
///
/// **Not read off the first `FillRectangle`.** That was the previous
/// derivation and it was wrong in a way no fill-bearing packet could
/// expose: the RDP's color-image register is durable across submissions,
/// so a packet may compose into a target it never re-declares. The
/// decoder's own `raw_dpc::plan_texture_rectangle` already derives a
/// texrect's declared `ColorFramebuffer` write accesses from that same
/// durable `state.color_image()`, so reading a packet-local fill here made
/// the executor and the decoder answer one question two ways. Measured on
/// WM2000: a real packet of 14 texrects, 4 loads and zero fills, every
/// texrect declaring a four-access write run, aborted the run because
/// `fills.first()` was `None`.
///
/// The fill is retained as a **cross-check**, not a source: a fill whose
/// own `color_image` disagrees with the tracked register is a decoder /
/// executor divergence and is refused by name rather than silently
/// preferring either.
///
/// Builds the registry on the first admitted color-target command ever,
/// exactly as the fill path did, and for the same reason: neither
/// `try_new` nor `create` has a memory layout to build it from.
fn command_color_image(plan: &PlanCollector, kind: ColorCommandKind) -> Option<ColorImage> {
    match kind {
        ColorCommandKind::Fill(index) => {
            let fill = &plan.fills[index].1;
            Some(ColorImage::from_wire(
                image_format(fill.color_image.format),
                pixel_size(fill.color_image.size),
                fill.color_image.width,
                fill.color_image.address,
            ))
        }
        ColorCommandKind::Texrect(index) => plan.texrect_commands[index].5,
        ColorCommandKind::RawTriangle(index) => plan.raw_triangle_commands[index].color_image,
    }
}

fn command_seed_access_index(plan: &PlanCollector, kind: ColorCommandKind) -> Option<u32> {
    match kind {
        ColorCommandKind::Fill(index) => plan.fills[index].1.seed_access_index,
        ColorCommandKind::Texrect(index) => {
            plan.texrect_commands[index].0.and_then(|span| span.seed_access_index)
        }
        ColorCommandKind::RawTriangle(index) => {
            plan.raw_triangle_commands[CommandIndex::new(index)]
                .span
                .seed_access_index
        }
    }
}

fn resolve_captured_target_seed_bytes(
    key: ColorTargetKey,
    plan: &PlanCollector,
    reads: &CapturedGuestReadAuthority,
    schedule: &[(u32, ColorCommandKind)],
) -> Result<Option<Vec<u8>>, WgpuRawDpcExecutionError> {
    let Some(access_index) = schedule
        .iter()
        .find_map(|&(_, kind)| command_seed_access_index(plan, kind))
    else {
        return Ok(None);
    };
    let access_position = usize::try_from(access_index)
        .map_err(|_| WgpuRawDpcExecutionError::MissingFillSeedBytes { access_index })?;
    let expected = plan
        .accesses
        .get(access_position)
        .copied()
        .ok_or(WgpuRawDpcExecutionError::MissingFillSeedBytes { access_index })?;
    let captured = reads
        .bytes(access_index, expected)
        .ok_or(WgpuRawDpcExecutionError::MissingFillSeedBytes { access_index })?;
    Ok(Some(logical_bytes_from_captured_rdram(key, captured)))
}

/// Earlier target runs of the packet being executed, with their guest writes
/// in journal order (`write_counts[i]` leading writes belong to `targets[i]`).
#[derive(Clone, Copy)]
pub(super) struct PriorTargetRuns<'a> {
    pub(super) targets: &'a [InitializedCandidateColorTarget],
    pub(super) write_counts: &'a [usize],
    pub(super) writes: &'a [CompletedWrite],
}

impl PriorTargetRuns<'_> {
    pub(super) const NONE: Self = Self {
        targets: &[],
        write_counts: &[],
        writes: &[],
    };

    fn for_each_guest_write_payload(
        self,
        mut visit: impl FnMut(fn64_render_ir::PhysicalRange, &[u8]),
    ) {
        let mut writes = self.writes;
        for (target, &count) in self.targets.iter().zip(self.write_counts) {
            let (own, rest) = writes.split_at(count);
            visit_target_write_payloads(target, own, &mut visit);
            writes = rest;
        }
    }
}

/// Visits each of `target`'s staged guest writes with the bytes it copies
/// into RDRAM, sliced from the target's full image at the write's range.
pub(super) fn visit_target_write_payloads(
    target: &InitializedCandidateColorTarget,
    writes: &[CompletedWrite],
    visit: &mut impl FnMut(fn64_render_ir::PhysicalRange, &[u8]),
) {
    let base = target.key().address().get();
    let bytes = target.device_bytes().device_bytes();
    for write in writes {
        let ResourceRegion::Rdram { range, .. } = write.access().region() else {
            unreachable!("fill_completed_writes accepts only RDRAM color writes")
        };
        let start = (range.start().get() - base) as usize;
        visit(range, &bytes[start..start + range.len() as usize]);
    }
}

/// Bytes of the exact generation `candidate` chains from: the latest prior
/// run of this packet or the durable resident, and only when its generation
/// is the candidate's predecessor. A candidate whose key was superseded has
/// no predecessor, so stale bytes of an older generation are never reused.
fn chained_target_seed(
    registry: &ColorTargetRegistry,
    prior_targets: &[InitializedCandidateColorTarget],
    candidate: &CandidateColorTarget,
    prior_task_checkpoint: bool,
) -> Option<(Vec<u8>, ColorCoverageState)> {
    let predecessor = candidate.predecessor()?;
    let key = candidate.key();
    if let Some(prior) = prior_targets.iter().rev().find(|prior| prior.key() == key) {
        return (prior.generation() == predecessor).then(|| {
            (
                prior.device_bytes().device_bytes().to_vec(),
                prior.coverage().clone(),
            )
        });
    }
    if prior_task_checkpoint {
        return None;
    }
    registry
        .residents()
        .iter()
        .find(|resident| resident.key() == key && resident.generation() == predecessor)
        .and_then(|resident| {
            Some((
                resident.try_device_bytes()?.device_bytes().to_vec(),
                resident.try_coverage()?.clone(),
            ))
        })
}

/// Seed for a candidate with no predecessor: its captured guest bytes,
/// overlaid in order with every guest write an earlier task member or an
/// earlier target run of this packet produced over the same bytes.
///
/// Captured guest reads are taken before any member of the transaction
/// executes, while the transaction's own writes reach RDRAM only at
/// publication. Overlaying them reproduces the RDRAM the target would hold if
/// each submission had committed before the next one read it, which is how
/// `fn64-render-reference` processes the same stream.
pub(super) fn resolve_transaction_seed_bytes(
    plan: &PlanCollector,
    reads: &CapturedGuestReadAuthority,
    earlier_task_writes: Option<&VecDeque<PendingFillPublication>>,
    registry: Option<&ColorTargetRegistry>,
    prior_runs: PriorTargetRuns<'_>,
    key: ColorTargetKey,
    schedule: &[(u32, ColorCommandKind)],
) -> Result<Option<Vec<u8>>, WgpuRawDpcExecutionError> {
    let Some(mut bytes) = resolve_captured_target_seed_bytes(key, plan, reads, schedule)? else {
        return Ok(None);
    };
        let mut overlay = |range: fn64_render_ir::PhysicalRange, payload: &[u8]| {
            overlay_rdram_bytes(key, &mut bytes, range, payload);
        };
        for earlier in earlier_task_writes.into_iter().flatten() {
            earlier.for_each_guest_write_payload(&mut overlay);
            if let PendingColorPublication::DeferredGpuResident(deferred) = &earlier.color {
                if let Some(resident) = registry.and_then(|reg| {
                    reg.residents()
                        .iter()
                        .find(|r| r.key() == deferred.key())
                        .and_then(|r| r.try_device_bytes().map(|b| (r.key(), b)))
                }) {
                    let (res_key, res_bytes) = resident;
                    let base = res_key.address().get();
                    let prior_count: usize = earlier.prior_target_write_counts.iter().sum();
                    for write in earlier.guest_writes.iter().skip(prior_count) {
                        let ResourceRegion::Rdram { range, .. } = write.access().region() else {
                            continue;
                        };
                        let start = (range.start().get() - base) as usize;
                        let end = start + range.len() as usize;
                        if let Some(slice) = res_bytes.device_bytes().get(start..end) {
                            overlay(range, slice);
                        }
                    }
                }
            }
        }
    prior_runs.for_each_guest_write_payload(&mut overlay);
    Ok(Some(bytes))
}

fn resolve_transaction_hidden_coverage<'a>(
    registry: &'a ColorTargetRegistry,
    earlier_task_writes: Option<&VecDeque<PendingFillPublication>>,
    prior_runs: PriorTargetRuns<'_>,
) -> std::borrow::Cow<'a, crate::targets::RdramHiddenCoverage> {
    let has_earlier = earlier_task_writes.is_some_and(|writes| !writes.is_empty());
    if !has_earlier && prior_runs.targets.is_empty() {
        return std::borrow::Cow::Borrowed(registry.hidden_coverage_ref());
    }
    let mut hidden = registry.hidden_coverage_ref().clone();
    for earlier in earlier_task_writes.into_iter().flatten() {
        earlier.apply_hidden_coverage(&mut hidden);
    }
    for prior in prior_runs.targets {
        let _ = hidden.try_apply_direct(
            prior.key(),
            prior.device_bytes().device_bytes(),
            prior.coverage(),
        );
    }
    std::borrow::Cow::Owned(hidden)
}

fn overlay_rdram_bytes(
    key: ColorTargetKey,
    bytes: &mut [u8],
    range: fn64_render_ir::PhysicalRange,
    payload: &[u8],
) {
    let base = key.address().get();
    let start = range.start().get().max(base);
    let end = range.end().min(key.range().end());
    if start >= end {
        return;
    }
    let source = (start - range.start().get()) as usize..(end - range.start().get()) as usize;
    bytes[(start - base) as usize..(end - base) as usize].copy_from_slice(&payload[source]);
}

/// Where a packet's depth image comes from at one command position.
fn fill_visible_bottom(
    collector: &ExecutionCollector<'_>,
    index: usize,
    extent: crate::targets::ColorTargetExtent,
) -> Option<u32> {
    let (_, fill, mode, scissor, ..) = &collector.plan.fills[index];
    let rect = crate::FillRectangle::from_wire_fields(
        fill.upper_left_x,
        fill.upper_left_y,
        fill.lower_right_x,
        fill.lower_right_y,
    );
    match crate::targets::resolve_fill_bounds(
        rect,
        mode.cycle_type(),
        *scissor,
        extent.width(),
        extent.height(),
    ) {
        crate::PrimitiveClip::Empty => Some(0),
        crate::PrimitiveClip::Visible(bounds) => Some(bounds.bottom()),
    }
}

fn texrect_visible_bottom(
    collector: &ExecutionCollector<'_>,
    index: usize,
    extent: crate::targets::ColorTargetExtent,
) -> Option<u32> {
    let (_, triangle_index, ..) = collector.plan.texrect_commands[index];
    let draw_state = &collector.plan.triangles[triangle_index].draw;
    let Some(viewport) = draw_state.viewport else {
        return Some(0);
    };
    let [columns, rows] = crate::targets::TexrectDraw::screen_bounds(viewport);
    let clipped = crate::targets::clip_texrect_pixel_bounds_for_cycle(
        columns,
        rows,
        draw_state.scissor,
        extent.width(),
        extent.height(),
        draw_state.other_mode.cycle_type(),
    );
    match clipped {
        crate::PrimitiveClip::Empty => Some(0),
        crate::PrimitiveClip::Visible(bounds) => Some(bounds.bottom()),
    }
}

#[derive(Clone, Copy)]
struct DepthSources<'a> {
    registry: &'a ColorTargetRegistry,
    prior: PriorTargetRuns<'a>,
}

fn larger_extent(
    left: crate::targets::ColorTargetExtent,
    right: crate::targets::ColorTargetExtent,
) -> crate::targets::ColorTargetExtent {
    if right.pixels() > left.pixels() {
        right
    } else {
        left
    }
}

/// One `SetZImage` address as this packet sees it.
struct PacketDepthEntry {
    address: u32,
    /// The longest linear run any draw loaded, drawn or only compared against.
    cells: Vec<crate::targets::DepthCell>,
    /// The depth image's extent apart from this packet's draws.
    backing: Option<crate::targets::ColorTargetExtent>,
    /// The extent to publish. Only [`PacketDepthWorkspace::update`] sets it, so
    /// a compare cannot create, grow or replace a durable depth surface.
    updated: Option<crate::targets::ColorTargetExtent>,
}

impl PacketDepthEntry {
    fn durable_pixels(&self) -> u32 {
        self.updated
            .or(self.backing)
            .map_or(0, |extent| extent.pixels())
    }
}

#[derive(Default)]
struct PacketDepthWorkspace {
    seeds: Vec<(PhysicalRange, Arc<[u8]>)>,
    entries: Vec<PacketDepthEntry>,
    /// The entry updated since the entries last agreed on shared memory.
    ahead: Option<u32>,
}

impl PacketDepthWorkspace {
    /// Carries the latest updates into every entry that names the same memory.
    fn share_updates(&mut self) {
        let Some(address) = self.ahead.take() else {
            return;
        };
        let Some(index) = self.entries.iter().position(|entry| entry.address == address) else {
            return;
        };
        let drawn = std::mem::take(&mut self.entries[index].cells);
        let durable = self.entries[index].durable_pixels() as usize;
        for entry in &mut self.entries {
            crate::targets::copy_shared_depth(
                (entry.address, &mut entry.cells),
                (address, &drawn[..durable]),
            );
        }
        self.entries[index].cells = drawn;
    }

    /// The image registered memory and this packet's earlier commands give a
    /// `SetZImage` at `address`.
    fn seed(
        &self,
        address: u32,
        extent: crate::targets::ColorTargetExtent,
        sources: DepthSources<'_>,
    ) -> Vec<crate::targets::DepthCell> {
        let mut cells = seed_depth_cells(address, extent, sources, &self.seeds);
        for entry in self.entries.iter().filter(|entry| entry.updated.is_some()) {
            let drawn = &entry.cells[..entry.durable_pixels() as usize];
            crate::targets::copy_shared_depth((address, &mut cells), (entry.address, drawn));
        }
        cells
    }

    /// Loads the linear run of `extent` cells at `z_addr` and returns its entry's
    /// index.
    /// SetZImage carries only an address. As in the reference renderer's
    /// load_rdp_depth_image, each draw indexes linear Z with its color width.
    fn load(
        &mut self,
        z_addr: u32,
        extent: crate::targets::ColorTargetExtent,
        sources: DepthSources<'_>,
    ) -> usize {
        if self.ahead != Some(z_addr) {
            self.share_updates();
        }
        if let Some(pos) = self.entries.iter().position(|entry| entry.address == z_addr) {
            let held = self.entries[pos].cells.len();
            if held < extent.pixels() as usize {
                let tail = self.seed(z_addr, extent, sources);
                self.entries[pos].cells.extend_from_slice(&tail[held..]);
            }
            return pos;
        }
        // Preserve cells beyond a narrower view when publishing this packet.
        let backing = sources
            .registry
            .depth_at(z_addr)
            .map(|(size, _)| size)
            .into_iter()
            .chain(
                sources
                    .registry
                    .residents()
                    .iter()
                    .map(|resident| resident.key())
                    .chain(sources.prior.targets.iter().map(|prior| prior.key()))
                    .filter(|key| {
                        key.address().get() == z_addr && key.format() == ColorTargetFormat::Rgba16
                    })
                    .map(ColorTargetKey::resident_extent),
            )
            .reduce(larger_extent);
        let loaded = backing.map_or(extent, |backing| larger_extent(extent, backing));
        let cells = self.seed(z_addr, loaded, sources);
        self.entries.push(PacketDepthEntry {
            address: z_addr,
            cells,
            backing,
            updated: None,
        });
        self.entries.len() - 1
    }

    /// The cells a draw without `Z_UPD` compares against.
    fn view(
        &mut self,
        z_addr: u32,
        extent: crate::targets::ColorTargetExtent,
        sources: DepthSources<'_>,
    ) -> &[crate::targets::DepthCell] {
        let index = self.load(z_addr, extent, sources);
        &self.entries[index].cells[..extent.pixels() as usize]
    }

    /// The cells a `Z_UPD` draw writes. The packet publishes them.
    fn update(
        &mut self,
        z_addr: u32,
        extent: crate::targets::ColorTargetExtent,
        sources: DepthSources<'_>,
    ) -> &mut [crate::targets::DepthCell] {
        let index = self.load(z_addr, extent, sources);
        self.ahead = Some(z_addr);
        let entry = &mut self.entries[index];
        // An equal run of another shape takes this draw's shape: publication
        // keeps a GPU attachment only when the staged extent matches it.
        entry.updated = Some(
            entry
                .updated
                .or(entry.backing)
                .map_or(extent, |held| larger_extent(extent, held)),
        );
        &mut entry.cells[..extent.pixels() as usize]
    }

    /// The depth memory for any combined-cycle draw (`Fill`, `Texrect`, or
    /// `RawTriangle`), or `None` when it neither compares nor updates depth.
    /// A clipped-empty rectangle needs no binding. Short surfaces expose
    /// only the resident prefix to the CPU raster.
    fn bind_for_mode(
        &mut self,
        mode: OtherMode,
        z_image_address: Option<u32>,
        triangle_index: usize,
        key: ColorTargetKey,
        required_rows: Option<u32>,
        sources: DepthSources<'_>,
    ) -> Result<Option<crate::targets::DepthCells<'_>>, WgpuRawDpcExecutionError> {
        if !matches!(mode.cycle_type(), CycleType::OneCycle | CycleType::TwoCycle)
            || !(mode.depth_compare_enabled() || mode.depth_update_enabled())
            || required_rows == Some(0)
        {
            return Ok(None);
        }
        let z_addr = z_image_address
            .ok_or(WgpuRawDpcExecutionError::DepthDrawWithoutZImage { triangle_index })?;
        let extent = crate::targets::resident_depth_extent(z_addr, key.extent(), key.address().layout())
            .ok_or(WgpuRawDpcExecutionError::DepthDrawOutsideRdram { triangle_index })?;
        Ok(Some(if mode.depth_update_enabled() {
            crate::targets::DepthCells::ReadWrite(self.update(z_addr, extent, sources))
        } else {
            crate::targets::DepthCells::ReadOnly(self.view(z_addr, extent, sources))
        }))
    }

    /// The depth memory `scheduled` may reach, or `None` when it neither
    /// compares nor updates depth.
    fn bind(
        &mut self,
        plan: &PlanCollector,
        scheduled: &ScheduledRawTriangle,
        key: ColorTargetKey,
        sources: DepthSources<'_>,
    ) -> Result<Option<crate::targets::DepthCells<'_>>, WgpuRawDpcExecutionError> {
        let mode = plan.triangles[scheduled.triangle_index].draw.other_mode;
        self.bind_for_mode(
            mode,
            scheduled.z_image_address,
            scheduled.triangle_index.get(),
            key,
            None,
            sources,
        )
    }

    fn sync_color_write(
        &mut self,
        key: ColorTargetKey,
        bytes: &[u8],
        writes: &[CompletedWrite],
    ) {
        let base = key.address().get();
        let write_ranges: Vec<(u32, u32)> = writes
            .iter()
            .filter_map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    return None;
                };
                Some((range.start().get(), range.len()))
            })
            .collect();
        if write_ranges.is_empty() {
            return;
        }
        self.share_updates();
        for entry in &mut self.entries {
            if entry.address == base
                && key.format() == ColorTargetFormat::Rgba16
                && key.resident_extent().pixels() > entry.durable_pixels()
            {
                // Cells past the durable image were stand-ins for a compare.
                entry.cells.truncate(entry.durable_pixels() as usize);
                crate::targets::extend_depth_from_color(&mut entry.cells, &bytes[..key.range().len() as usize]);
                entry.backing = Some(key.resident_extent());
                entry.updated = entry.updated.map(|_| key.resident_extent());
            }
            for &(start, len) in &write_ranges {
                let offset = (start - base) as usize;
                crate::targets::overlay_color_on_depth(
                    &mut entry.cells,
                    entry.address,
                    start,
                    &bytes[offset..offset + len as usize],
                );
            }
        }
    }

    fn has_update_overlapping(&self, range: fn64_render_ir::PhysicalRange) -> bool {
        self.entries.iter().any(|entry| {
            entry.updated.is_some_and(|extent| {
                let end = entry.address.saturating_add(extent.pixels().saturating_mul(2));
                entry.address < range.end() && range.start().get() < end
            })
        })
    }

    fn into_staged(mut self) -> Vec<crate::targets::StagedDepthSurface> {
        self.share_updates();
        self.entries
            .into_iter()
            .filter_map(|mut entry| {
                let extent = entry.updated?;
                entry.cells.truncate(extent.pixels() as usize);
                Some(crate::targets::StagedDepthSurface {
                    address: entry.address,
                    extent,
                    cells: std::sync::Arc::new(entry.cells),
                })
            })
            .collect()
    }
}

/// Guest halfwords supply the baseline. Resident RDP writes can be newer
/// than the capture, as can earlier color runs in this packet.
fn seed_depth_cells(
    addr: u32,
    extent: crate::targets::ColorTargetExtent,
    sources: DepthSources<'_>,
    seeds: &[(PhysicalRange, Arc<[u8]>)],
) -> Vec<crate::targets::DepthCell> {
    let DepthSources { registry, prior } = sources;
    let pixels = extent.pixels() as usize;
    let mut cells = match registry.depth_at(addr) {
        Some((_, durable)) if durable.len() >= pixels => durable.to_vec(),
        _ => {
            let mut cells = vec![crate::targets::DepthCell::ZERO; pixels];
            for (range, bytes) in seeds {
                crate::targets::overlay_color_on_depth(
                    &mut cells,
                    addr,
                    range.start().get(),
                    bytes,
                );
            }
            registry.seed_shared_depth(addr, &mut cells);
            cells
        }
    };
    prior.for_each_guest_write_payload(|range, bytes| {
        crate::targets::overlay_color_on_depth(&mut cells, addr, range.start().get(), bytes);
    });
    cells
}

/// Each draw can bind its own Z address. Prior runs are always CPU draws,
/// even when the last run is eligible for deferred GPU execution.
fn materialize_cpu_depth_sources(
    collector: &mut ExecutionCollector<'_>,
    key: ColorTargetKey,
    schedule: &[(u32, ColorCommandKind)],
) -> Result<(), WgpuRawDpcExecutionError> {
    if collector.rdp_raster_session.is_none() {
        return Ok(());
    }
    let mut previous = None;
    for &(_, kind) in schedule {
        let (mode, z_addr) = match kind {
            ColorCommandKind::RawTriangle(index) => {
                let scheduled = &collector.plan.raw_triangle_commands[CommandIndex::new(index)];
                (
                    collector.plan.triangles[scheduled.triangle_index]
                        .draw
                        .other_mode,
                    scheduled.z_image_address,
                )
            }
            ColorCommandKind::Fill(index) => (
                collector.plan.fills[index].2,
                collector.plan.fills[index].9,
            ),
            ColorCommandKind::Texrect(index) => {
                let (_, tri_idx, _, _, _, _, _, z_addr) = collector.plan.texrect_commands[index];
                (collector.plan.triangles[tri_idx].draw.other_mode, z_addr)
            }
        };
        if !matches!(mode.cycle_type(), CycleType::OneCycle | CycleType::TwoCycle)
            || !(mode.depth_compare_enabled() || mode.depth_update_enabled())
        {
            continue;
        }
        // Only representable attachments can be resident. The CPU draw
        // itself still validates the binding in command order.
        let Some(addr) = z_addr else {
            continue;
        };
        if previous == Some(addr) {
            continue;
        }
        let Ok(phys) = fn64_render_ir::PhysicalAddress::try_new(addr) else {
            continue;
        };
        let Some(extent) =
            crate::targets::resident_depth_extent(addr, key.extent(), key.address().layout())
        else {
            continue;
        };
        if let Ok(zk) = crate::targets::rdp_raster::ZBufferKey::try_new(phys, extent) {
            materialize_gpu_overlapping_into_registry(collector, zk.range())?;
        }
        previous = Some(addr);
    }
    Ok(())
}

/// Executes an earlier target run in a multi-`SetColorImage` packet (e.g. a
/// Z-buffer clear preceding the main color-buffer clear/draws).
#[allow(clippy::too_many_arguments)]
fn stage_prior_target_run(
    collector: &mut ExecutionCollector<'_>,
    packet: &WorkloadPacket,
    tmem: &TexrectTmemSource<'_>,
    image: ColorImage,
    schedule: &[(u32, ColorCommandKind)],
    prior_batch: &mut ColorTargetExecutionBatch,
    prior_targets: &[InitializedCandidateColorTarget],
    prior_target_write_counts: &[usize],
    prior_guest_writes: &[CompletedWrite],
    depth_workspace: &mut PacketDepthWorkspace,
) -> Result<Option<(InitializedCandidateColorTarget, Vec<CompletedWrite>)>, WgpuRawDpcExecutionError> {
    let key = color_target_key_for_image(collector, packet, image)?;
    let mut trial_batch = prior_batch.clone();
    let (candidate, _) = trial_batch.begin_candidate(
        collector
            .color_targets
            .as_ref()
            .expect("color_target_key_for_image populates the registry"),
        key,
    )?;
    let registry = collector
        .color_targets
        .as_ref()
        .expect("color_target_key_for_image populates the registry");
    let seed = match chained_target_seed(registry, prior_targets, &candidate, false) {
        Some(found) => Some(found),
        None if candidate.predecessor().is_none() => resolve_transaction_seed_bytes(
            &collector.plan,
            &collector.reads,
            collector.earlier_task_writes,
            Some(registry),
            PriorTargetRuns {
                targets: prior_targets,
                write_counts: prior_target_write_counts,
                writes: prior_guest_writes,
            },
            key,
            schedule,
        )?
        .map(|bytes| (bytes, ColorCoverageState::unknown(key.extent()))),
        None => None,
    };
    let (mut accumulated, mut ordered_coverage) = match seed {
        Some((bytes, mut coverage)) => {
            coverage.reconcile_unknown_from_hidden(
                || {
                    resolve_transaction_hidden_coverage(
                        registry,
                        collector.earlier_task_writes,
                        PriorTargetRuns {
                            targets: prior_targets,
                            write_counts: prior_target_write_counts,
                            writes: prior_guest_writes,
                        },
                    )
                },
                key,
                &bytes,
            );
            (Some(bytes), Some(coverage))
        }
        None => (None, Some(ColorCoverageState::unknown(key.extent()))),
    };
    let mut claimed: Option<TargetRectangle> = None;
    let mut declared: Vec<ResourceAccess> = Vec::new();
    let mut last_completed: Option<CompletedColorTargetWrite> = None;

    let strips = strip_schedule_enabled(
        collector,
        own_color_command_input_enabled(),
        move_color_accumulator_enabled(),
    );
    let prior = PriorTargetRuns {
        targets: prior_targets,
        write_counts: prior_target_write_counts,
        writes: prior_guest_writes,
    };
    let mut remaining = schedule;
    while let Some((_, kind)) = remaining.first() {
        if strips {
            if let Some(segment) = strip_segment(collector, key, remaining, accumulated.is_some()) {
                stage_strip_parallel_segment(
                    collector,
                    &candidate,
                    &segment,
                    tmem,
                    &mut accumulated,
                    &mut ordered_coverage,
                    depth_workspace,
                    prior,
                    &mut claimed,
                    &mut declared,
                )?;
                remaining = &remaining[segment.commands.len()..];
                continue;
            }
        }
        remaining = &remaining[1..];
        let outcome = match *kind {
            ColorCommandKind::Fill(index) => {
                let mode = collector.plan.fills[index].2;
                let z_addr = collector.plan.fills[index].9;
                let required_rows = fill_visible_bottom(collector, index, key.extent());
                let registry = collector
                    .color_targets
                    .as_ref()
                    .expect("color_target_key populates the registry");
                let depth_cells = depth_workspace.bind_for_mode(
                    mode,
                    z_addr,
                    index,
                    key,
                    required_rows,
                    DepthSources { registry, prior },
                )?;
                execute_scheduled_fill(
                    collector,
                    &candidate,
                    index,
                    &mut accumulated,
                    &mut ordered_coverage,
                    depth_cells,
                )?
            }
            ColorCommandKind::Texrect(index) => {
                if accumulated.is_none() {
                    return Err(missing_target_bytes_error(&candidate).into());
                }
                let (_, triangle_index, _, command_index, _, _, _, z_addr) =
                    collector.plan.texrect_commands[index];
                let mode = collector.plan.triangles[triangle_index].draw.other_mode;
                let required_rows = texrect_visible_bottom(collector, index, key.extent());
                let registry = collector
                    .color_targets
                    .as_ref()
                    .expect("color_target_key populates the registry");
                let depth_cells = depth_workspace.bind_for_mode(
                    mode,
                    z_addr,
                    triangle_index,
                    key,
                    required_rows,
                    DepthSources { registry, prior },
                )?;
                match tmem {
                    TexrectTmemSource::Pending { pending, prefixes } => {
                        match prefix_before(prefixes, command_index) {
                            Some(prefix) => execute_scheduled_texrect(
                                collector,
                                &candidate,
                                &pending.prefix_image(prefix)?,
                                true,
                                index,
                                &mut accumulated,
                                &mut ordered_coverage,
                                claimed,
                                depth_cells,
                            )?,
                            None => execute_scheduled_texrect(
                                collector,
                                &candidate,
                                collector.physical,
                                false,
                                index,
                                &mut accumulated,
                                &mut ordered_coverage,
                                claimed,
                                depth_cells,
                            )?,
                        }
                    }
                    TexrectTmemSource::Committed(state) => execute_scheduled_texrect(
                        collector,
                        &candidate,
                        *state,
                        false,
                        index,
                        &mut accumulated,
                        &mut ordered_coverage,
                        claimed,
                        depth_cells,
                    )?,
                }
            }
            ColorCommandKind::RawTriangle(index) => {
                let index = CommandIndex::new(index);
                let resident =
                    color_command_input_for_candidate(&mut accumulated, true, &candidate)?;
                let command_coverage = ordered_coverage.take();
                let scheduled = &collector.plan.raw_triangle_commands[index];
                let command_index = scheduled.command_index;
                let registry = collector
                    .color_targets
                    .as_ref()
                    .expect("color_target_key populates the registry");
                let depth_cells = depth_workspace.bind(
                    &collector.plan,
                    scheduled,
                    key,
                    DepthSources { registry, prior },
                )?;
                let drawn = match tmem {
                    TexrectTmemSource::Pending { pending, prefixes } => {
                        match prefix_before(prefixes, command_index) {
                            Some(prefix) => execute_scheduled_raw_triangle(
                                collector,
                                &candidate,
                                index,
                                resident,
                                &pending.prefix_image(prefix)?,
                                true,
                                depth_cells,
                                command_coverage,
                            )?,
                            None => execute_scheduled_raw_triangle(
                                collector,
                                &candidate,
                                index,
                                resident,
                                collector.physical,
                                false,
                                depth_cells,
                                command_coverage,
                            )?,
                        }
                    }
                    TexrectTmemSource::Committed(state) => execute_scheduled_raw_triangle(
                        collector,
                        &candidate,
                        index,
                        resident,
                        *state,
                        false,
                        depth_cells,
                        command_coverage,
                    )?,
                };
                crate::PrimitiveClip::Visible(drawn)
            }
        };
        let crate::PrimitiveClip::Visible((completed, accesses)) = outcome else {
            continue;
        };
        claimed = Some(union_target_rectangle(completed.rectangle(), claimed));
        declared.extend(accesses);
        if remaining.is_empty() {
            last_completed = Some(completed);
        } else {
            let (bytes, coverage) = completed.into_task_accumulator();
            accumulated = Some(bytes);
            ordered_coverage = Some(coverage);
        }
    }

    let completed = match last_completed {
        Some(completed) => completed,
        None => {
            let Some(final_claimed) = claimed else {
                return Ok(None);
            };
            let bytes = accumulated.expect("drawn command populated accumulated bytes");
            let device_bytes = crate::DeviceColorBytes::new_for_fill(
                key,
                candidate.generation(),
                key.format(),
                bytes,
            )?;
            CompletedColorTargetWrite::new_for_fill(
                key,
                candidate.generation(),
                key.range(),
                final_claimed,
                device_bytes,
                ordered_coverage,
            )
        }
    };
    let completed = completed.with_claimed_rectangle(
        claimed.expect("a drawn prior run claimed at least one rectangle"),
    );
    let mut initialized = candidate.admit_completed_initialization(completed)?;
    let guest_writes = fill_completed_writes(key, initialized.device_bytes(), &declared)?;
    initialized.prevalidate_hidden_for_writes(&guest_writes)?;
    *prior_batch = trial_batch;
    Ok(Some((initialized, guest_writes)))
}

/// Derives the [`ColorTargetKey`] for one command-position `SetColorImage`
/// and initializes the color-target registry on first use.
pub(super) fn color_target_key_for_image(
    collector: &mut ExecutionCollector<'_>,
    packet: &WorkloadPacket,
    image: ColorImage,
) -> Result<ColorTargetKey, WgpuRawDpcExecutionError> {
    let Some(extent) = collector.configured_target_extent else {
        return Err(WgpuRawDpcExecutionError::NoColorTargetHeight);
    };
    let rows = collector.plan.target_rows.rows(image, extent.height);
    let key = ColorTargetKey::bind_packet_image(image, rows, packet.memory_layout())?;
    if collector.color_targets.is_none() {
        *collector.color_targets = Some(ColorTargetRegistry::try_new(
            packet.memory_layout(),
            COLOR_TARGET_REGISTRY_CAPACITY,
        )?);
    }
    Ok(key)
}

/// Materializes one captured guest-RDRAM target seed into the flat N64-logical
/// byte order [`crate::DeviceColorBytes`] and [`RdramHiddenCoverage`] expect.
///
/// [`CapturedGuestRead`]'s contract (`fn64-render-ir/src/guest_read.rs`) is
/// already N64-logical byte order: both ABI producers
/// (`session_dispatch.rs` and `guest_read_arena.rs`) and
/// [`crate::conformance::ConformanceSession`] unswizzle ABI native-word
/// storage (`offset ^ 3`) via `RdramView::copy_logical_bytes` at capture time
/// (commit `4262c610`). Re-applying an `offset ^ 3` swap here would invert
/// already-logical bytes back into raw storage order, swapping adjacent
/// RGBA16 columns and byte-reversing every seeded halfword (a defect hidden
/// when framebuffers are seeded with palindromic `0xffff`).
pub(super) fn logical_bytes_from_captured_rdram(key: ColorTargetKey, captured: &[u8]) -> Vec<u8> {
    let mut bytes = captured.to_vec();
    // A capture ends at the last resident pixel. Raster and coverage use full rows.
    if key.has_partial_row() && captured.len() == key.range().len() as usize {
        bytes.resize(key.raster_bytes(), 0);
    }
    bytes
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct PrefixSlotIndex(usize);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum GpuScheduleIneligibleReason {
    UnsupportedFillMode,
    UnsupportedTexrectMode,
    UnsupportedTriangleMode,
    TriangleLodStage,
    MissingDrawOrTileState,
    MultipleZImagesInPacket,
    InterpenetratingCoverageWrap,
    EmptyVisibleSchedule,
    MissingColorSeed,
    InvalidZBufferKey,
    /// The tile shader indexes depth with the colour extent, so a Z image that
    /// holds fewer resident rows runs on the CPU.
    ZImageOverhangsRdram,
    PartialColorRow,
}

struct LoweredGpuSchedule {
    batch: crate::targets::rdp_raster::RdpDrawBatch,
    declared: Vec<ResourceAccess>,
    claimed: TargetRectangle,
    z_key: Option<crate::targets::rdp_raster::ZBufferKey>,
    first_fill_covers_full_target: bool,
}

enum GpuScheduleLowering {
    Ineligible(GpuScheduleIneligibleReason),
    Lowered(LoweredGpuSchedule),
}

fn lower_schedule_for_gpu_rdp_raster(
    collector: &ExecutionCollector<'_>,
    candidate: &CandidateColorTarget,
    key: ColorTargetKey,
    schedule: &[(u32, ColorCommandKind)],
    tmem: &TexrectTmemSource<'_>,
) -> GpuScheduleLowering {
    use crate::targets::rdp_raster::{
        RdpDrawBatch, RdpDrawCommand, RdpFillRectOp, RdpRawTriangleOp, RdpTexRectOp,
        RdpTriangleTexture, TmemSnapshot, ZBufferKey,
    };

    let extent = key.extent();
    if key.has_partial_row() {
        return GpuScheduleLowering::Ineligible(GpuScheduleIneligibleReason::PartialColorRow);
    }
    let mut committed_tmem_snap: Option<TmemSnapshot> = None;
    let mut pending_tmem_snaps: Vec<(PrefixSlotIndex, TmemSnapshot)> = Vec::new();

    let mut resolve_tmem_snapshot =
        |command_index: u32, triangle_index: usize| -> Option<TmemSnapshot> {
            match tmem {
                TexrectTmemSource::Pending { pending, prefixes } => {
                    let slot = prefixes
                        .iter()
                        .rposition(|(load_index, _)| *load_index < command_index)
                        .map(PrefixSlotIndex);
                    match slot {
                        Some(slot_idx) => {
                            if let Some((_, existing)) =
                                pending_tmem_snaps.iter().find(|(p, _)| *p == slot_idx)
                            {
                                return Some(existing.clone());
                            }
                            let prefix = &prefixes[slot_idx.0].1;
                            let image = pending.prefix_image(prefix).ok()?;
                            super::convert::verify_tmem_identity(&image, true, triangle_index)
                                .ok()?;
                            let proj = super::convert::project_proposed_image(&image).ok()?;
                            let snap = TmemSnapshot::new(proj);
                            pending_tmem_snaps.push((slot_idx, snap.clone()));
                            Some(snap)
                        }
                        None => {
                            super::convert::verify_tmem_identity(
                                collector.physical,
                                false,
                                triangle_index,
                            )
                            .ok()?;
                            Some(
                                committed_tmem_snap
                                    .get_or_insert_with(|| {
                                        TmemSnapshot::new(project_committed_tmem(
                                            collector.physical,
                                        ))
                                    })
                                    .clone(),
                            )
                        }
                    }
                }
                TexrectTmemSource::Committed(state) => {
                    super::convert::verify_tmem_identity(*state, false, triangle_index).ok()?;
                    Some(
                        committed_tmem_snap
                            .get_or_insert_with(|| {
                                TmemSnapshot::new(project_committed_tmem(*state))
                            })
                            .clone(),
                    )
                }
            }
        };

    let mut commands = Vec::with_capacity(schedule.len());
    let mut declared: Vec<ResourceAccess> = Vec::new();
    let mut claimed: Option<TargetRectangle> = None;
    let mut bound_z_addr: Option<fn64_render_ir::PhysicalAddress> = None;
    let mut first_fill_covers_full_target = false;

    for (schedule_pos, &(_, kind)) in schedule.iter().enumerate() {
        match kind {
            ColorCommandKind::Fill(index) => {
                let (_, fill, fill_other_mode, fill_scissor, ..) = &collector.plan.fills[index];
                let other_mode = *fill_other_mode;
                if other_mode.cycle_type() != CycleType::Fill
                    || fill_scissor.is_some_and(|s| s.mode() & 2 != 0)
                {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedFillMode,
                    );
                }
                let Some(fill_color_val) = fill.fill_color else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                let scissor =
                    super::convert::texrect_scissor_or_full_target(*fill_scissor, extent);
                let rectangle = FillRectangle::from_wire_fields(
                    fill.upper_left_x,
                    fill.upper_left_y,
                    fill.lower_right_x,
                    fill.lower_right_y,
                );
                let Ok(maybe_op) = RdpFillRectOp::try_new(
                    key,
                    other_mode,
                    FillColor::from_wire(fill_color_val.value),
                    rectangle,
                    scissor,
                ) else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedFillMode,
                    );
                };
                let Some(op) = maybe_op else {
                    continue;
                };
                let Ok(accesses) = super::convert::fill_accesses(&collector.plan.accesses, fill)
                else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                let r = op.rect();
                if schedule_pos == 0 && r.covers(extent) {
                    first_fill_covers_full_target = true;
                }
                let Ok(rect) = TargetRectangle::try_new(
                    r.x0(),
                    r.y0(),
                    r.x1() - r.x0() + 1,
                    r.y1() - r.y0() + 1,
                ) else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedFillMode,
                    );
                };
                claimed = Some(union_target_rectangle(rect, claimed));
                declared.extend_from_slice(accesses);
                commands.push(RdpDrawCommand::FillRect(op));
            }
            ColorCommandKind::Texrect(index) => {
                let (
                    span,
                    triangle_index,
                    tile_index,
                    command_index,
                    flipped_axes,
                    _,
                    raw_rect,
                    _,
                ) = collector.plan.texrect_commands[index];
                let Some(span) = span else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                let draw_state = &collector.plan.triangles[triangle_index].draw;
                let Some(viewport) = draw_state.viewport else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                let other_mode = draw_state.other_mode;
                if other_mode.texture_filter() == crate::TextureFilter::Average
                    || other_mode.depth_compare_enabled()
                    || other_mode.depth_update_enabled()
                {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedTexrectMode,
                    );
                }
                let slot = |index: u8| {
                    crate::targets::TexrectTileBinding::try_from_neutral_slot(
                        collector.plan.triangles[triangle_index].neutral_tiles
                            [usize::from(index)],
                    )
                };
                let (Ok(tile0), Ok(tile1)) = (slot(tile_index), slot((tile_index + 1) & 7))
                else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                let tiles = crate::targets::TexrectTileBindings::new(tile0, tile1);
                let upper_left = draw_state.vertices[0].texcoord;
                let second = &collector.plan.triangles[triangle_index + 1].draw;
                let lower_right = second.vertices[0].texcoord;
                let Ok(draw) = super::convert::build_scheduled_texrect_draw(
                    viewport,
                    upper_left,
                    lower_right,
                    other_mode,
                    flipped_axes,
                    raw_rect,
                ) else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedTexrectMode,
                    );
                };
                let start = span.first_access_index as usize;
                let Some(end) = start.checked_add(span.access_count as usize) else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                let Some(accesses) = collector
                    .plan
                    .accesses
                    .get(start..end)
                    .filter(|slice| !slice.is_empty())
                else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                if verify_accesses_inside(accesses, key).is_err() {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                }
                let scissor =
                    super::convert::texrect_scissor_or_full_target(draw_state.scissor, extent);
                if scissor.mode() & 2 != 0 {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedTexrectMode,
                    );
                }
                if matches!(
                    crate::targets::texrect::clip_texrect_extent_for_cycle(
                        draw,
                        Some(scissor),
                        extent.width(),
                        extent.height(),
                        other_mode.cycle_type(),
                    ),
                    crate::PrimitiveClip::Empty
                ) {
                    continue;
                }
                let Some(tmem_snap) = resolve_tmem_snapshot(command_index, triangle_index) else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                let shading = crate::targets::TexrectShading::new(
                    draw_state.combine_params,
                    draw_state.env_color,
                    draw_state.prim_color,
                )
                .with_constants(draw_state.combiner_constants);
                let blend_registers = crate::targets::TexrectBlendRegisters::new(
                    draw_state.blend_color,
                    draw_state.fog_color,
                );
                let Ok(op) = RdpTexRectOp::try_new(
                    other_mode,
                    draw,
                    tiles,
                    tmem_snap,
                    other_mode.texture_lut_mode(),
                    shading,
                    blend_registers,
                    Some(scissor),
                ) else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedTexrectMode,
                    );
                };
                // The tile raster shader uploads no `SetConvert`/`SetKey*`
                // registers; decline here, before any readback, rather than
                // at batch submission.
                if op.combiner().reads_constant_registers() {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedTexrectMode,
                    );
                }
                let Ok(rect) = claimed_rectangle_from_accesses(key, accesses, triangle_index)
                else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                claimed = Some(union_target_rectangle(rect, claimed));
                declared.extend_from_slice(accesses);
                commands.push(RdpDrawCommand::TexRect(op));
            }
            ColorCommandKind::RawTriangle(index) => {
                let cmd_idx = CommandIndex::new(index);
                let scheduled = &collector.plan.raw_triangle_commands[cmd_idx];
                let triangle_index = scheduled.triangle_index;
                let command_index = scheduled.command_index;
                let triangle_z_addr = scheduled.z_image_address;
                let draw_state = &collector.plan.triangles[triangle_index].draw;
                let Ok(triangle) = decode_scheduled_raw_triangle(collector, cmd_idx) else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                let Ok(accesses) = scheduled_raw_triangle_accesses(collector, candidate, cmd_idx)
                else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                let other_mode = draw_state.other_mode;
                if other_mode.texture_filter() == crate::TextureFilter::Average {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedTriangleMode,
                    );
                }
                let wants_depth =
                    other_mode.depth_compare_enabled() || other_mode.depth_update_enabled();
                if wants_depth {
                    let Some(z_addr_raw) = triangle_z_addr else {
                        return GpuScheduleLowering::Ineligible(
                            GpuScheduleIneligibleReason::MissingDrawOrTileState,
                        );
                    };
                    let Ok(z_addr) = fn64_render_ir::PhysicalAddress::try_new(z_addr_raw) else {
                        return GpuScheduleLowering::Ineligible(
                            GpuScheduleIneligibleReason::InvalidZBufferKey,
                        );
                    };
                    if crate::targets::resident_depth_extent(z_addr_raw, extent, key.address().layout())
                        != Some(extent)
                    {
                        return GpuScheduleLowering::Ineligible(
                            GpuScheduleIneligibleReason::ZImageOverhangsRdram,
                        );
                    }
                    if let Some(prev_z) = bound_z_addr {
                        if prev_z != z_addr {
                            return GpuScheduleLowering::Ineligible(
                                GpuScheduleIneligibleReason::MultipleZImagesInPacket,
                            );
                        }
                    } else {
                        bound_z_addr = Some(z_addr);
                    }
                    if other_mode.compares_interpenetrating_depth() {
                        return GpuScheduleLowering::Ineligible(
                            GpuScheduleIneligibleReason::InterpenetratingCoverageWrap,
                        );
                    }
                }
                let shading = crate::targets::TexrectShading::new(
                    draw_state.combine_params,
                    draw_state.env_color,
                    draw_state.prim_color,
                )
                .with_constants(draw_state.combiner_constants);
                // The GPU raster has no per-pixel LOD stage; drawing such a
                // triangle from its base tile would be a silent substitution.
                if crate::targets::triangle_runs_lod_stage(other_mode, &triangle, shading) {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::TriangleLodStage,
                    );
                }
                let tile_usage = shading.tile_usage_for_combined_cycle(other_mode.cycle_type());
                let texture = if triangle.flags().textured() && tile_usage.needs_tile0() {
                    let tile_index = usize::from(triangle.tile().get());
                    match collector.plan.triangles[triangle_index].neutral_tiles[tile_index] {
                        (Some(descriptor), Some(size)) => {
                            let Ok(tile) = crate::targets::TexrectTileBinding::try_from_neutral(
                                descriptor, size,
                            ) else {
                                return GpuScheduleLowering::Ineligible(
                                    GpuScheduleIneligibleReason::MissingDrawOrTileState,
                                );
                            };
                            let Some(tmem_snap) =
                                resolve_tmem_snapshot(command_index, triangle_index.get())
                            else {
                                return GpuScheduleLowering::Ineligible(
                                    GpuScheduleIneligibleReason::MissingDrawOrTileState,
                                );
                            };
                            Some(RdpTriangleTexture::new(tile, tmem_snap, other_mode))
                        }
                        _ => {
                            return GpuScheduleLowering::Ineligible(
                                GpuScheduleIneligibleReason::MissingDrawOrTileState,
                            );
                        }
                    }
                } else {
                    None
                };
                let blend_registers = crate::targets::TexrectBlendRegisters::new(
                    draw_state.blend_color,
                    draw_state.fog_color,
                );
                let scissor =
                    super::convert::texrect_scissor_or_full_target(draw_state.scissor, extent);
                let Ok(maybe_op) = RdpRawTriangleOp::try_new(
                    key,
                    other_mode,
                    triangle,
                    shading,
                    blend_registers,
                    texture,
                    draw_state.prim_depth,
                    scissor,
                ) else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedTriangleMode,
                    );
                };
                let Some(op) = maybe_op else {
                    continue;
                };
                if op.combiner().reads_constant_registers() {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::UnsupportedTriangleMode,
                    );
                }
                let Ok(rect) =
                    claimed_rectangle_from_accesses(key, &accesses, triangle_index.get())
                else {
                    return GpuScheduleLowering::Ineligible(
                        GpuScheduleIneligibleReason::MissingDrawOrTileState,
                    );
                };
                claimed = Some(union_target_rectangle(rect, claimed));
                declared.extend(accesses);
                commands.push(RdpDrawCommand::RawTriangle(op));
            }
        }
    }

    if commands.is_empty() {
        return GpuScheduleLowering::Ineligible(GpuScheduleIneligibleReason::EmptyVisibleSchedule);
    }
    let Some(final_claimed) = claimed else {
        return GpuScheduleLowering::Ineligible(GpuScheduleIneligibleReason::EmptyVisibleSchedule);
    };
    let Ok(batch) = RdpDrawBatch::try_new(key, commands) else {
        return GpuScheduleLowering::Ineligible(GpuScheduleIneligibleReason::UnsupportedTriangleMode);
    };
    let z_key = match bound_z_addr {
        Some(addr) => {
            let Ok(zk) = ZBufferKey::try_new(addr, extent) else {
                return GpuScheduleLowering::Ineligible(
                    GpuScheduleIneligibleReason::InvalidZBufferKey,
                );
            };
            Some(zk)
        }
        None => None,
    };

    GpuScheduleLowering::Lowered(LoweredGpuSchedule {
        batch,
        declared,
        claimed: final_claimed,
        z_key,
        first_fill_covers_full_target,
    })
}

/// Lazily materializes any dirty GPU-resident color or depth surface in
/// `collector.rdp_raster_session` overlapping `range` into `collector.color_targets`,
/// so any CPU fallback, seed read, or prior-target run sees 100% bit-exact host bytes.
fn materialize_gpu_overlapping_into_registry(
    collector: &mut ExecutionCollector<'_>,
    range: fn64_render_ir::PhysicalRange,
) -> Result<(), WgpuRawDpcExecutionError> {
    let Some(session) = collector.rdp_raster_session.as_deref_mut() else {
        return Ok(());
    };
    let Some(registry) = collector.color_targets.as_mut() else {
        return Ok(());
    };
    let dirty_colors = session.dirty_color_keys_overlapping(range);
    let dirty_depths = session.dirty_z_keys_overlapping(range);
    let has_deferred_resident = registry.residents().iter().any(|r| {
        r.deferred_surface_generation().is_some()
            && crate::targets::physical_ranges_overlap(r.key().range(), range)
    });
    if dirty_colors.is_empty() && dirty_depths.is_empty() && !has_deferred_resident {
        return Ok(());
    }
    let mut materialize_color =
        |registry: &mut ColorTargetRegistry, rb: crate::targets::rdp_raster::SurfaceReadback| {
            if let Some(task) = collector.task_gpu_coherence.as_deref_mut() {
                task.readbacks
                    .push(super::state::TaskGpuReadback::Color(rb.clone()));
            }
            registry.materialize_deferred_resident(rb.key, rb.generation, rb.bytes, rb.coverage)
        };
    for color_key in dirty_colors {
        match session.materialize_lazy(color_key) {
            Ok(Some(rb)) => {
                materialize_color(registry, rb)?;
            }
            Ok(None) => {}
            Err(err) => {
                session.invalidate(color_key);
                return Err(WgpuRawDpcExecutionError::GpuRdpRaster(err.to_string()));
            }
        }
    }
    // Also upgrade any deferred resident in `registry` whose GPU surface was
    // already read back (Clean with cached host bytes) during an earlier step.
    let deferred_remaining: Vec<(ColorTargetKey, crate::targets::rdp_raster::SurfaceGeneration)> =
        registry
            .residents()
            .iter()
            .filter_map(|r| {
                crate::targets::physical_ranges_overlap(r.key().range(), range)
                    .then(|| r.deferred_surface_generation().map(|sg| (r.key(), sg)))
                    .flatten()
            })
            .collect();
    for (color_key, expected_sg) in deferred_remaining {
        if let Some((sg, rb)) = session
            .materialize_or_cached_committed(color_key)
            .map_err(|err| WgpuRawDpcExecutionError::GpuRdpRaster(err.to_string()))?
        {
            if sg == expected_sg {
                materialize_color(registry, rb)?;
            }
        }
    }
    for z_key in dirty_depths {
        match session.materialize_z_lazy(z_key) {
            Ok(Some(z_rb)) => {
                let depth = crate::targets::StagedDepthSurface {
                    address: z_key.address().get(),
                    extent: z_key.extent(),
                    cells: std::sync::Arc::new(z_rb.cells),
                };
                registry.publish_depth_surface(&depth);
                if let Some(task) = collector.task_gpu_coherence.as_deref_mut() {
                    task.readbacks
                        .push(super::state::TaskGpuReadback::Depth(depth));
                }
            }
            Ok(None) => {}
            Err(err) => {
                session.invalidate_z(z_key);
                return Err(WgpuRawDpcExecutionError::GpuRdpRaster(err.to_string()));
            }
        }
    }
    Ok(())
}

/// Strongly-typed color seed source for `try_execute_schedule_on_gpu_rdp_raster`.
enum GpuColorSeedSource<'a> {
    /// Target surface is already GPU-resident and coherent; do not touch host bytes.
    ReuseResident,
    /// Target surface may require initial GPU seeding from host bytes/coverage.
    HostSeed {
        accumulated: Option<&'a [u8]>,
        ordered_coverage: Option<&'a ColorCoverageState>,
    },
}

/// Strongly-typed result of GPU-routed schedule execution separating
/// host-materialized (`MaterializeHostDigest`) from zero-readback GPU-resident
/// (`DeferredGpuResident`) completion.
enum GpuScheduleOutcome {
    Materialized {
        completed: CompletedColorTargetWrite,
        declared: Vec<ResourceAccess>,
        commit_token: crate::targets::rdp_raster::session::GpuRdpCommitToken,
    },
    Deferred {
        claimed: TargetRectangle,
        declared: Vec<ResourceAccess>,
        commit_token: crate::targets::rdp_raster::session::GpuRdpCommitToken,
    },
}

fn deferred_gpu_completed_writes(
    submission: fn64_render_ir::SubmissionIdentity,
    key: ColorTargetKey,
    surface_gen: crate::targets::rdp_raster::SurfaceGeneration,
    declared: &[ResourceAccess],
) -> Result<Vec<CompletedWrite>, WgpuRawDpcExecutionError> {
    let mut out = Vec::with_capacity(declared.len());
    let sub_bytes = submission.digest().as_bytes();
    let key_addr = key.address().get().to_be_bytes();
    let key_w = key.extent().width().to_be_bytes();
    let key_h = key.extent().height().to_be_bytes();
    let surf_gen = surface_gen.as_u64().to_be_bytes();
    for &access in declared {
        let ResourceRegion::Rdram { range, .. } = access.region() else {
            return Err(WgpuRawDpcExecutionError::Effect(
                ValidationError::EffectAccessMismatch {
                    field: "deferred gpu color write",
                    index: out.len(),
                },
            ));
        };
        let start = range.start().get().to_be_bytes();
        let len = range.len().to_be_bytes();
        let op = access.operation().get().to_be_bytes();
        let token = fn64_render_ir::DeferredGpuWriteToken::derive(
            b"fn64.render-wgpu.deferred-gpu-write.v1\0",
            &[
                &sub_bytes, &key_addr, &key_w, &key_h, &surf_gen, &op, &start, &len,
            ],
        );
        let write = CompletedWrite::try_new(access, range.len(), token)
            .map_err(WgpuRawDpcExecutionError::Effect)?;
        out.push(write);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn finish_gpu_rdp_schedule_outcome(
    submission: fn64_render_ir::SubmissionIdentity,
    candidate: CandidateColorTarget,
    key: ColorTargetKey,
    outcome: GpuScheduleOutcome,
    prior_targets: Vec<InitializedCandidateColorTarget>,
    prior_target_write_counts: Vec<usize>,
    prior_guest_writes: Vec<CompletedWrite>,
    mut depth_workspace: PacketDepthWorkspace,
) -> Result<Option<StagedFill>, WgpuRawDpcExecutionError> {
    match outcome {
        GpuScheduleOutcome::Materialized {
            completed,
            declared,
            commit_token,
        } => {
            let mut initialized = candidate.admit_completed_initialization(completed)?;
            let final_guest_writes =
                fill_completed_writes(key, initialized.device_bytes(), &declared)?;
            initialized.prevalidate_hidden_for_writes(&final_guest_writes)?;
            depth_workspace.sync_color_write(
                key,
                initialized.device_bytes().device_bytes(),
                &final_guest_writes,
            );
            let mut guest_writes = prior_guest_writes;
            guest_writes.extend(final_guest_writes);
            Ok(Some(StagedFill {
                prior_targets,
                prior_target_write_counts,
                staged_depths: depth_workspace.into_staged(),
                color: PendingColorPublication::Full(initialized),
                guest_writes,
                prepared_sparse_checkpoint: None,
                cpu_phase_attributed: false,
                execution_backend: ColorExecutionBackend::GpuRdpRaster(commit_token),
            }))
        }
        GpuScheduleOutcome::Deferred {
            claimed,
            declared,
            commit_token,
        } => {
            let final_guest_writes = deferred_gpu_completed_writes(
                submission,
                key,
                commit_token.color_surface_gen,
                &declared,
            )?;
            let mut guest_writes = prior_guest_writes;
            guest_writes.extend(final_guest_writes);
            let deferred = crate::targets::DeferredGpuTargetPublication {
                candidate,
                rectangle: claimed,
                surface_generation: commit_token.color_surface_gen,
            };
            Ok(Some(StagedFill {
                prior_targets,
                prior_target_write_counts,
                staged_depths: depth_workspace.into_staged(),
                color: PendingColorPublication::DeferredGpuResident(deferred),
                guest_writes,
                prepared_sparse_checkpoint: None,
                cpu_phase_attributed: false,
                execution_backend: ColorExecutionBackend::GpuRdpRaster(commit_token),
            }))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_execute_schedule_on_gpu_rdp_raster(
    collector: &mut ExecutionCollector<'_>,
    candidate: &CandidateColorTarget,
    key: ColorTargetKey,
    schedule: &[(u32, ColorCommandKind)],
    tmem: &TexrectTmemSource<'_>,
    seed_source: GpuColorSeedSource<'_>,
    prior_targets: &[InitializedCandidateColorTarget],
    prior_target_write_counts: &[usize],
    prior_guest_writes: &[CompletedWrite],
    depth_workspace: &mut PacketDepthWorkspace,
) -> Result<Option<GpuScheduleOutcome>, WgpuRawDpcExecutionError> {
    use crate::targets::rdp_raster::session::{DepthAttachmentSeed, GpuRdpCommitToken};
    use crate::targets::rdp_raster::{DepthSeed, RdpRasterError, SurfaceSeed};

    // Under `MaterializeHostDigest`, every GPU execution immediately forces a
    // full-target GPU->CPU staging copy, `device.poll(Wait)`, and full-target
    // unpack. For pure rectangle schedules (no `RawTriangle` commands), CPU
    // execution avoids the GPU sync stall and full-target readback completely
    // while producing bit-identical output.
    if collector.dpc_readback_mode == crate::DpcReadbackMode::MaterializeHostDigest
        && !schedule
            .iter()
            .any(|&(_, kind)| matches!(kind, ColorCommandKind::RawTriangle(_)))
    {
        return Ok(None);
    }

    let lowered = match lower_schedule_for_gpu_rdp_raster(collector, candidate, key, schedule, tmem)
    {
        GpuScheduleLowering::Ineligible(_reason) => return Ok(None),
        GpuScheduleLowering::Lowered(lowered) => lowered,
    };

    let reuse_resident = matches!(seed_source, GpuColorSeedSource::ReuseResident);
    let color_seed = match seed_source {
        GpuColorSeedSource::ReuseResident => None,
        GpuColorSeedSource::HostSeed {
            accumulated,
            ordered_coverage,
        } => match (accumulated, ordered_coverage) {
            (Some(bytes), Some(cov)) => Some(SurfaceSeed::Existing {
                bytes,
                coverage: cov,
            }),
            (None, _) if lowered.first_fill_covers_full_target => {
                Some(SurfaceSeed::ZeroedFullCoverage)
            }
            _ => return Ok(None),
        },
    };

    let extent = key.extent();
    let updates_depth = lowered.batch.updates_depth();
    let z_key = lowered.z_key;

    // A GPU attachment represents one extent. Switching views must merge
    // updates into the linear host image, including its untouched tail.
    if let Some(zk) = z_key {
        let address = zk.address().get();
        let other_extent = depth_workspace
            .entries
            .iter()
            .any(|entry| {
                entry.updated.is_some_and(|size| {
                    let end = entry.address.saturating_add(size.pixels().saturating_mul(2));
                    (entry.address, size) != (address, extent)
                        && entry.address < zk.range().end()
                        && address < end
                })
            })
            || collector.color_targets.as_ref().is_some_and(|registry| {
                registry
                    .depth_at(address)
                    .is_some_and(|(size, _)| size != extent)
                    || registry.residents().iter().any(|resident| {
                        let key = resident.key();
                        key.address().get() == address
                            && key.format() == ColorTargetFormat::Rgba16
                            && key.extent().pixels() > extent.pixels()
                    })
            })
            || collector
                .rdp_raster_session
                .as_deref()
                .is_some_and(|session| session.has_other_drawn_z_overlapping(zk))
            || prior_targets.iter().any(|prior| {
                prior.key().address().get() == address && prior.key().extent() != extent
            });
        // Until publication the old attachment can still appear committed.
        // A preceding color clear will also evict it when that member publishes.
        let shadow_changed = collector.earlier_task_writes.is_some_and(|pending| {
            pending.iter().any(|member| {
                zk.overlaps_range(member.color.key().range())
                    || member
                        .prior_targets
                        .iter()
                        .any(|target| zk.overlaps_range(target.key().range()))
                    || (matches!(member.execution_backend, ColorExecutionBackend::Cpu)
                        && member
                            .staged_depths
                            .iter()
                            .any(|depth| {
                                let len = depth.extent.pixels().saturating_mul(2);
                                depth.address < zk.range().end()
                                    && address < depth.address.saturating_add(len)
                            }))
            })
        });
        if other_extent || shadow_changed {
            return Ok(None);
        }
    }

    let prior = PriorTargetRuns {
        targets: prior_targets,
        write_counts: prior_target_write_counts,
        writes: prior_guest_writes,
    };
    let prior_touched_color = prior_targets.iter().any(|p| p.key() == key);
    let prior_touched_z = z_key.is_some_and(|zk| {
        prior_targets
            .iter()
            .any(|p| zk.overlaps_range(p.key().range()))
    });
    let z_already_in_workspace = z_key.is_some_and(|zk| {
        depth_workspace
            .entries
            .iter()
            .any(|e| e.address == zk.address().get())
    });

    // Reuse GPU-resident Z ONLY when it holds a committed depth generation (or
    // a coherent intra-task-batch depth generation) and no prior target in this
    // packet touched it.
    let depth_seed_cells: Option<Vec<crate::targets::DepthCell>> = if let Some(zk) = z_key {
        let can_reuse_gpu_z = !prior_touched_z
            && !z_already_in_workspace
            && collector.rdp_raster_session.as_deref().is_some_and(|s| {
                s.is_z_coherent_committed(zk)
                    || collector
                        .task_gpu_coherence
                        .as_deref()
                        .is_some_and(|coh| coh.is_z_coherent(zk, s.current_z_surface_gen(zk)))
            });
        if can_reuse_gpu_z {
            None
        } else {
            // Materialize any dirty GPU color/Z target overlapping `zk.range()`
            // (e.g. a GPU FillRectangle Z-clear targeting `SetZImage`) before
            // reading host depth cells from `ColorTargetRegistry`.
            materialize_gpu_overlapping_into_registry(collector, zk.range())?;
            let registry = collector
                .color_targets
                .as_ref()
                .expect("color_target_key populates the registry");
            let sources = DepthSources { registry, prior };
            let address = zk.address().get();
            Some(if updates_depth {
                depth_workspace.update(address, extent, sources).to_vec()
            } else {
                depth_workspace.view(address, extent, sources).to_vec()
            })
        }
    } else {
        None
    };

    let dpc_readback_mode = collector.dpc_readback_mode;
    let color_is_coherent = collector.rdp_raster_session.as_deref().is_some_and(|s| {
        s.is_color_coherent_with(key, candidate.predecessor())
            || collector.task_gpu_coherence.as_deref().is_some_and(|coh| {
                coh.is_color_coherent(
                    key,
                    candidate.predecessor(),
                    s.current_color_surface_gen(key),
                )
            })
    });
    let session = collector
        .rdp_raster_session
        .as_deref_mut()
        .expect("caller checked rdp_raster_session.is_some()");

    if prior_touched_color || !color_is_coherent {
        session.invalidate(key);
    }
    let depth_attachment = match z_key {
        None => DepthAttachmentSeed::None,
        Some(zk) => {
            if let Some(cells) = depth_seed_cells.as_deref() {
                session.invalidate_z(zk);
                DepthAttachmentSeed::Bound {
                    key: zk,
                    seed_if_missing: DepthSeed::ExistingCells(cells),
                }
            } else {
                DepthAttachmentSeed::Bound {
                    key: zk,
                    seed_if_missing: DepthSeed::Zeroed,
                }
            }
        }
    };

    let submit_result = if reuse_resident {
        session.submit_batch_reusing_resident(depth_attachment, &lowered.batch)
    } else {
        session.submit_batch(
            color_seed.expect("HostSeed path validated color_seed"),
            depth_attachment,
            &lowered.batch,
        )
    };
    let fences = match submit_result {
        Ok(fences) => fences,
        Err(
            RdpRasterError::GpuUnsupported(_)
            | RdpRasterError::UnreconciledSeedCoverage
            | RdpRasterError::InconsistentSeedCoverage { .. },
        ) => {
            return Ok(None);
        }
        Err(err) => {
            session.invalidate(key);
            if let Some(zk) = z_key {
                session.invalidate_z(zk);
            }
            return Err(WgpuRawDpcExecutionError::GpuRdpRaster(err.to_string()));
        }
    };

    // Zero-readback play-mode fast path: 0 `device.poll(Wait)` stalls!
    if dpc_readback_mode == crate::DpcReadbackMode::DeferredGpuResident {
        let color_surface_gen = fences.color_fence().generation();
        let z_commit = z_key.and_then(|zk| fences.depth_fence().map(|f| (zk, f.generation())));
        if let Some(coh) = collector.task_gpu_coherence.as_deref_mut() {
            coh.record_color(key, candidate.generation(), color_surface_gen);
            if let Some((zk, z_gen)) = z_commit {
                coh.record_z(zk, z_gen);
            }
        }
        let commit_token = GpuRdpCommitToken {
            updates_depth,
            color_key: key,
            color_surface_gen,
            z_commit,
        };
        lowered.batch.count_gpu_rectangle_shade_reads();
        return Ok(Some(GpuScheduleOutcome::Deferred {
            claimed: lowered.claimed,
            declared: lowered.declared,
            commit_token,
        }));
    }

    let color_rb = match session.materialize_lazy(key) {
        Ok(Some(rb)) => rb,
        Err(RdpRasterError::GpuShaderTrap { .. }) => {
            // Sticky GPU TMEM/inter-cvg shader trap: evict and delegate to CPU
            // so the authoritative path surfaces the exact typed `(column, row, source)` error.
            session.invalidate(key);
            if let Some(zk) = z_key {
                session.invalidate_z(zk);
            }
            return Ok(None);
        }
        Err(err) => {
            session.invalidate(key);
            if let Some(zk) = z_key {
                session.invalidate_z(zk);
            }
            return Err(WgpuRawDpcExecutionError::GpuRdpRaster(err.to_string()));
        }
        Ok(None) => {
            return Err(WgpuRawDpcExecutionError::GpuRdpRaster(
                "freshly submitted GPU color surface unexpectedly returned None on readback".into(),
            ));
        }
    };

    let z_commit = if let Some(zk) = z_key {
        if updates_depth {
            let z_rb = match session.materialize_z_lazy(zk) {
                Ok(Some(rb)) => rb,
                Err(err) => {
                    session.invalidate(key);
                    session.invalidate_z(zk);
                    return Err(WgpuRawDpcExecutionError::GpuRdpRaster(err.to_string()));
                }
                Ok(None) => {
                    return Err(WgpuRawDpcExecutionError::GpuRdpRaster(
                        "freshly updated GPU z-buffer unexpectedly returned None on readback"
                            .into(),
                    ));
                }
            };
            let registry = collector
                .color_targets
                .as_ref()
                .expect("color_target_key populates the registry");
            let dst = depth_workspace.update(
                zk.address().get(),
                extent,
                DepthSources { registry, prior },
            );
            dst.copy_from_slice(&z_rb.cells);
            Some((zk, fences.depth_fence().expect("bound z fence").generation()))
        } else {
            fences.depth_fence().map(|f| (zk, f.generation()))
        }
    } else {
        None
    };

    if let Some(coh) = collector.task_gpu_coherence.as_deref_mut() {
        coh.record_color(
            key,
            candidate.generation(),
            fences.color_fence().generation(),
        );
        if let Some((zk, z_gen)) = z_commit {
            coh.record_z(zk, z_gen);
        }
    }

    let device_bytes = crate::DeviceColorBytes::new_for_fill(
        key,
        candidate.generation(),
        key.format(),
        color_rb.bytes,
    )?;
    let completed = CompletedColorTargetWrite::new_for_fill(
        key,
        candidate.generation(),
        key.range(),
        lowered.claimed,
        device_bytes,
        Some(color_rb.coverage),
    );
    let commit_token = GpuRdpCommitToken {
        updates_depth,
        color_key: key,
        color_surface_gen: fences.color_fence().generation(),
        z_commit,
    };
    lowered.batch.count_gpu_rectangle_shade_reads();
    Ok(Some(GpuScheduleOutcome::Materialized {
        completed,
        declared: lowered.declared,
        commit_token,
    }))
}
