use fn64_abi::raw_dpc_session_integration::{Factories, Field, ProbeBackend, Readback, Resident};
use fn64_render::{FullBackend, RawDpcAbiSession};
use fn64_render_reference::ReferenceBackend;
use fn64_render_wgpu::{DpcReadbackMode, PresentedField, TargetGeneration, WgpuBackend, WgpuKnobs};

struct Probe(Box<WgpuBackend>);

impl std::ops::Deref for Probe {
    type Target = dyn FullBackend;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref()
    }
}

impl std::ops::DerefMut for Probe {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut()
    }
}

struct Scanout(PresentedField);

impl Field for Scanout {
    fn size(&self) -> (u32, u32) {
        (self.0.width, self.0.height)
    }
    fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        self.0.pixel(x, y)
    }
    fn rgba8(&self) -> &[u8] {
        &self.0.rgba8
    }
}

impl ProbeBackend for Probe {
    fn into_backend(self: Box<Self>) -> Box<dyn FullBackend + Send> {
        self.0
    }
    fn valid_byte(&self, address: u16) -> Option<u8> {
        self.0.physical_tmem().valid_byte(address)
    }
    fn color_targets(&self) -> Option<Vec<Resident<'_>>> {
        Some(
            self.0
                .color_targets()?
                .residents()
                .iter()
                .map(|target| Resident {
                    address: target.key().address().get(),
                    generation: target.generation().get(),
                    bytes: target
                        .try_device_bytes()
                        .expect("host-materialized resident")
                        .device_bytes(),
                })
                .collect(),
        )
    }
    fn presented_field(&self) -> Option<Box<dyn Field>> {
        Some(Box::new(Scanout(self.0.presented_field()?.clone())))
    }
    fn enable_presented_source_field_delivery(&mut self) {
        self.0.enable_presented_source_field_delivery();
    }
}

fn backend(mode: Readback) -> (Box<dyn ProbeBackend>, RawDpcAbiSession) {
    let (backend, session) = match mode {
        Readback::Default => WgpuBackend::try_new(),
        Readback::DeferredGpuResident => WgpuBackend::try_new_with_knobs(&WgpuKnobs {
            dpc_readback_mode: DpcReadbackMode::DeferredGpuResident,
            ..WgpuKnobs::default()
        }),
    }
    .unwrap();
    (Box::new(Probe(Box::new(backend))), session)
}

static FACTORIES: Factories = Factories {
    backend,
    reference: |seed| {
        Box::new(match seed {
            None => ReferenceBackend::new(),
            Some(seed) => ReferenceBackend::new().with_noise_seed(seed),
        })
    },
    first_generation: TargetGeneration::FIRST.get(),
};

fn64_abi::with_abi_recomp_rs! { mod save_state; }

macro_rules! cases {
    ($module:path, $($name:ident),+ $(,)?) => {
        $(
            #[test]
            fn $name() {
                fn64_abi::raw_dpc_session_integration::install(&crate::FACTORIES);
                use $module as suite;
                suite::$name();
            }
        )+
    };
}

mod task_dispatch {
    mod rsp_commit {
        mod dispatch_lle {
            #[test]
            fn xbus_last_word_reaches_the_renderer_once_after_dmem_reuse() {
                let (backend, session) = fn64_render_wgpu::WgpuBackend::try_new().unwrap();
                fn64_abi::raw_dpc_session_integration::xbus_last_word_reaches_the_renderer_once_after_dmem_reuse(Box::new(backend), session);
            }
        }
    }

    mod tests {
        mod dispatch_c {
            #[test]
            fn task_batch_executes_ring_wrapped_texrect_and_advances_dpc_registers_to_post_wrap_end(
            ) {
                let (backend, session) = fn64_render_wgpu::WgpuBackend::try_new().unwrap();
                fn64_abi::raw_dpc_session_integration::task_batch_executes_ring_wrapped_texrect_and_advances_dpc_registers_to_post_wrap_end(Box::new(backend), session);
            }
        }
        mod raw_dpc_session_integration {
            fn64_abi::captured_packet_cases!(cases);
            cases!(
                fn64_abi::raw_dpc_session_integration,
                a_backend_resident_present_is_refused_by_name_not_generically,
                a_composed_fill_and_tmem_packet_lands_both_halves,
                a_composed_packet_with_a_partial_width_fill_keeps_its_disjoint_rows,
                a_dispatched_fill_publishes_the_hand_derived_rgba16_target_content,
                a_dispatched_odd_origin_fill_decodes_at_target_relative_columns,
                a_dispatched_partial_fill_rewrites_exactly_its_own_rectangle,
                a_fill_a_tmem_load_and_a_texrect_reach_guest_rdram_together,
                a_fill_composed_with_a_texrect_and_no_tmem_load_draws_power_on_texels,
                a_fill_followed_by_a_full_sync_admits_both_independently,
                a_fill_tmem_and_triangle_packet_completes_and_publishes_exactly_the_fill_image,
                a_one_cycle_texrect_reaches_guest_rdram_carrying_combiner_output,
                a_registered_wgpu_backend_survives_the_first_vi_present,
                a_rejected_guest_commit_leaves_guest_rdram_untouched,
                a_texel0_referencing_one_cycle_texrect_reaches_guest_rdram,
                a_tmem_only_submission_writes_no_guest_target_byte,
                an_admitted_fill_presents_through_the_real_vi_retrace_path,
                an_admitted_odd_origin_fill_writes_target_relative_columns_into_guest_rdram,
                an_admitted_partial_width_fill_writes_only_its_own_disjoint_rows,
                an_admitted_whole_target_fill_writes_its_image_into_guest_rdram,
                an_unimplemented_vi_filter_combination_still_panics_the_production_retrace_path,
                an_xbus_range_past_dmem_goes_on_at_its_start,
                both_composed_orders_dispatch_and_land_both_halves,
                deferred_gpu_resident_raw_pi_dma_partial_write_syncs_and_preserves_surrounding_gpu_pixels,
                deferred_gpu_resident_rsp_dma_read_and_partial_write_sync_before_access,
                deferred_gpu_resident_session_skips_rdram_copyback_and_lazy_syncs_on_read,
                dram_producer_admits_a_full_sync_site_and_schedules_dp_completion,
                dram_producer_falls_back_to_legacy_path_when_no_session_registered,
                dram_producer_full_sync_is_rejected_when_the_dp_slot_is_already_occupied,
                dram_producer_routes_a_partial_width_fill_through_the_session,
                dram_producer_routes_through_the_session_when_registered,
                dropping_the_transaction_before_completion_cancels_and_leaves_no_pending_submission,
                expanded_round_trip_is_the_identity_on_five_bits,
                frozen_dpc_status_poll_resumes_after_cpu_release,
                mismatched_backend_and_session_registration_traps_before_any_mutation,
                ordinal_and_fabric_state_advance_together_only_on_successful_publication,
                rgba32_dither_restoration_bit_16_presents_as_hardware_noop_on_the_production_retrace_path,
                rsp_driven_xbus_pending_loop_falls_back_to_legacy_path_when_no_session_registered,
                rsp_driven_xbus_pending_loop_routes_through_the_session_when_registered,
                rsp_task_completing_under_dp_freeze_latches_its_range_until_clear_freeze,
                rsp_tmem_source_overwritten_after_cmd_end_retains_the_submitted_preimage,
                rsp_tmem_source_overwritten_before_cmd_end_uses_the_new_bytes,
                rsp_tmem_source_without_an_overwrite_uses_the_cmd_end_preimage,
                shell_shaped_registration_reaches_the_raw_dpc_session_seam,
                sp_dma_reclears_a_materialized_z_image_between_depth_draws,
                the_noise_free_comparison_detects_a_single_perturbed_pixel,
                threaded_rsp_batch_joins_its_full_sync_receipt_to_the_real_dp_notification,
                threaded_trailing_dp_start_and_mode_bits_after_submission_in_completed_slice_are_preserved,
                threaded_trailing_dp_start_jump_after_in_slice_submission_survives_suspension_and_resume,
                three_fills_and_three_texrects_reach_guest_rdram_in_command_order,
                tmem_only_captures_still_take_the_zero_write_branch,
                trailing_dp_start_and_freeze_after_submission_in_completed_slice_are_preserved,
                trailing_dp_start_jump_after_in_slice_submission_survives_suspension_and_resume,
                xbus_producer_preserves_exact_source_bytes_into_the_submission_identity,
                xbus_producer_routes_through_the_session_when_registered,
            );
            fn64_abi::with_abi_recomp_rs! {
                cases!(
                    fn64_abi::raw_dpc_session_integration,
                    an_admitted_fill_reaches_the_write_barrier_journal,
                    deferred_gpu_resident_subrange_sync_advances_external_rdram_writer_epoch_for_whole_surface,
                );
            }
            mod audio_priority_join {
                cases!(
                    fn64_abi::raw_dpc_session_integration::audio_priority_join,
                    a_backend_error_at_the_retirement_join_unwinds_without_aborting,
                    a_vi_edge_before_the_retirement_deadline_presents_the_previous_field_without_joining,
                    a_vi_edge_during_a_blocked_batch_presents_the_committed_front_buffer_post_vi_field,
                    a_vi_edge_during_a_blocked_batch_presents_the_committed_front_buffer_source_field,
                    an_audio_lle_task_runs_to_sp_completion_while_the_graphics_gate_is_held,
                    dropping_backends_during_an_unwind_tolerates_a_panicked_in_flight_worker,
                    graphics_ostask_poll_resume_before_async_retirement_completes_without_worker_panic,
                    lle_poll_raw_graphics_joins_the_prior_owner_before_committing_dpc_registers,
                    lle_poll_resuming_at_a_device_boundary_schedules_retirement_from_that_boundary,
                    memory_rules_overlapping_gpu_predecessor_target_publishes_cleanly_at_deadline,
                    memory_rules_predicate_read_and_write_do_not_panic_while_async_dpc_worker_owns_backend,
                    perf_join_before_rsp_suspension_is_charged_once,
                    perf_join_inside_an_rsp_segment_is_charged_once,
                    poll_resume_after_pre_suspend_gated_join_does_not_resurrect_dpc_tx_bits,
                    poll_resume_after_retirement_during_suspension_does_not_resurrect_dpc_tx_bits,
                    raw_kick_mutating_dp_end_with_zero_submissions_joins_async_render_cleanly,
                    raw_rsp_live_dpc_end_poll_sees_the_previous_batch_drain,
                    resumed_poll_keeps_pipeline_idle_after_full_sync,
                    single_run_rdram_fifo_task_routes_through_threaded_render_worker,
                    suspended_poll_with_prior_dp_end_submission_settles_once_and_cancels_cleanly_on_cpu_halt,
                    teardown_and_reset_session_joins_inflight_rdp_worker_without_publishing,
                );
                fn64_abi::with_abi_field_costs! {
                    cases!(
                        fn64_abi::raw_dpc_session_integration::audio_priority_join,
                        field_costs_charge_the_real_drawing_join_inside_sound,
                    );
                }
                mod early_rdp {
                    cases!(
                        fn64_abi::raw_dpc_session_integration::audio_priority_join::early_rdp,
                        early_rdp_revalidates_mutated_sources_and_defers_partial_commands,
                        early_rdp_stream_matches_exit_batch_before_break_and_after_blocking_join,
                    );
                    fn64_abi::with_abi_recomp_rs! {
                        cases!(
                            fn64_abi::raw_dpc_session_integration::audio_priority_join::early_rdp,
                            early_rdp_cpu_store_flushes_color_and_depth_without_moving_the_interrupt,
                        );
                    }
                }
                mod trace_tests {
                    fn64_abi::with_abi_recomp_rs! {
                        cases!(
                            fn64_abi::raw_dpc_session_integration::audio_priority_join::trace_tests,
                            rcp_trace_links_batch_to_retirement_and_labels_rsp_dma,
                            rcp_trace_raw_signal,
                            rcp_trace_resumed_signal,
                            rcp_trace_shim_signal,
                        );
                    }
                }
            }
            mod committed_observations {
                cases!(
                    fn64_abi::raw_dpc_session_integration::committed_observations,
                    mixed_sources_follow_overlay_recognition,
                    mmio_full_sync_commits_once,
                    raw_sp_xbus_commits_once,
                    register_coverage_split_detach_rebind_fills_only_the_new_target,
                );
            }
            mod cost_shadow {
                cases!(
                    fn64_abi::raw_dpc_session_integration::cost_shadow,
                    a_batch_capped_at_a_field_is_unchanged,
                    a_batch_charged_by_its_estimate_is_unchanged,
                    a_batch_joined_by_later_graphics_is_unchanged,
                    a_batch_the_rsp_outlasts_is_unchanged,
                    a_list_started_by_the_cpu_is_unchanged,
                    a_task_drawn_during_its_dispatch_is_unchanged,
                    hw1_dependency_join_preserves_the_released_deadline,
                    hw1_released_policy_prices_first_end_and_overlaps_second_end,
                    the_digest_binds_the_drawing_state_only_where_it_is_charged,
                    the_work_policy_charges_the_work_between_the_rsp_and_one_field,
                );
            }
            mod freeze_release {
                cases!(
                    fn64_abi::raw_dpc_session_integration::freeze_release,
                    a_bus_change_at_the_release_leaves_the_parked_command_on_its_own_bus,
                    a_list_cut_anywhere_draws_the_same_picture,
                    a_parked_command_does_not_hold_back_the_next_rsp_list,
                    a_release_between_start_and_end_keeps_the_new_start,
                    a_resumed_command_keeps_its_bytes_on_the_route_without_a_session,
                    a_resumed_command_keeps_the_bytes_it_was_exposed_with,
                    an_empty_rsp_list_after_a_parked_command_leaves_the_dp_idle,
                    clear_freeze_after_an_audio_task_raises_dp,
                    clear_freeze_after_an_earlier_picture_and_an_audio_task_raises_dp,
                    clear_freeze_after_an_earlier_picture_raises_dp,
                    clear_freeze_after_the_task_ended_raises_dp,
                    commands_before_a_cut_one_run_at_once,
                    multi_member_batch_followed_by_freeze_release_and_split_texrect_stays_coherent,
                    multi_member_coalesced_batch_preserves_overwrite_alias_and_full_sync_order,
                    paced_rsp_cut_cannot_join_a_truncated_task_to_the_next_kick,
                    paced_rsp_cut_inside_texrect_matches_uninterrupted_draw,
                    paced_rsp_cut_with_live_retirement_keeps_the_same_fetch_cursor,
                );
            }
            mod netplay_shared_deadline {
                cases!(
                    fn64_abi::raw_dpc_session_integration::netplay_shared_deadline,
                    a_digest_during_a_handed_off_batch_ignores_worker_progress_and_binds_the_batch,
                    a_missing_si_poll_at_a_raw_dpc_retirement_deadline_leaves_the_renderer_untouched,
                    a_missing_si_read_poll_after_a_same_cycle_sp_dma_holds_before_the_dpc_retirement,
                );
            }
            mod rejection_rollback {
                cases!(
                    fn64_abi::raw_dpc_session_integration::rejection_rollback,
                    a_full_sync_refused_by_a_busy_dp_rolls_back_before_the_guest_parks,
                    a_refused_capture_admission_rolls_back_before_the_guest_parks,
                    a_rejected_fill_rolls_back_before_the_guest_parks,
                    a_rejected_load_tlut_rolls_back_before_the_guest_parks,
                    a_rejected_prefix_of_a_cut_range_rolls_back_the_written_end,
                    a_rejected_xbus_fill_rolls_back_before_the_guest_parks,
                    a_task_batch_the_backend_fails_rolls_back_before_the_guest_parks,
                    a_task_batch_the_planner_rejects_leaves_no_transaction,
                );
            }
            mod xbus_fetch_fence {
                cases!(
                    fn64_abi::raw_dpc_session_integration::xbus_fetch_fence,
                    a_later_graphics_task_pulls_the_retirement_to_the_next_cycle,
                    dp_retires_at_the_workload_deadline_however_late_the_worker_finishes,
                    guest_overwrites_after_fetch_handoff_cannot_change_the_rendered_batch,
                    guest_stores_into_the_pending_color_image_resolve_at_the_retirement_deadline,
                    handoff_ends_the_fetch_and_keeps_the_command_busy_until_the_deadline,
                );
                fn64_abi::with_abi_recomp_rs! {
                    cases!(
                        fn64_abi::raw_dpc_session_integration::xbus_fetch_fence,
                        cpu_rdram_store_into_later_overlapping_member_flushes_wire_order_prefix_and_preserves_newer_pixels,
                        cpu_rdram_store_into_parked_xbus_target_flushes_before_store_and_survives_retirement,
                    );
                }
                mod graphics_pi {
                    cases!(
                        fn64_abi::raw_dpc_session_integration::xbus_fetch_fence::graphics_pi,
                        early_publication_is_deterministic_across_fast_and_slow_workers,
                        early_publish_same_cycle_ties_follow_queue_order_in_both_directions,
                        intra_member_aba_reentry_preserves_intervening_pi_outside_final_rect_and_invalidates_stale_resident,
                        later_graphics_pull_in_after_early_publish_commits_remaining_runs_without_replaying_early_run,
                        per_run_publication_orders_early_vs_late_fills_against_pi_dma_and_ties,
                    );
                }
            }
        }
    }
}
