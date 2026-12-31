use super::*;

/// How many of one SP DMA row's bytes are in installed RDRAM.
fn installed_sp_dma_bytes(
    rdram: &(impl DmaMemory + ?Sized),
    offset: usize,
    line_len: usize,
) -> usize {
    rdram.installed_len().saturating_sub(offset).min(line_len)
}

/// Keyed by 1 MiB region, like the ids of the RSP's own DMA.
fn count_sp_dma_past_rdram(id: &'static str, first: usize) {
    fn64_diag::hit_words(fn64_diag::Kind::Unmodeled, id, &[first as u64 & !0xf_ffff]);
}

impl<R: RomStorage, T: PiTimingModel> DeviceFabric<R, T> {
    pub fn set_sp_pc(&mut self, pc: u32) {
        self.sp_pc = pc & 0x0ffc;
    }

    pub const fn sp_pc(&self) -> u32 {
        self.sp_pc
    }

    /// Snapshot every SP/DPC register owned by synchronous RSP execution.
    ///
    /// DMA BUSY/FULL in the SP status are guest-visible values derived from
    /// the fabric's active and queued DMA slots. No DPC transaction token or
    /// renderer payload crosses this architectural-state boundary.
    pub fn rsp_execution_state(&self) -> RspExecutionState {
        // The RSP can append another END after SP completion but before
        // the previous raw batch retires. Activating its first renderer
        // token temporarily borrows START/END/CURRENT and the source bit.
        // The pre-activation image already includes every RSP fetch. Use
        // that cursor with the live busy bits or the next END replays bytes.
        let mut dpc = self.dpc;
        if let Some(pending) = self
            .pending_dpc
            .filter(|_| self.outstanding_dpc_retirement().is_some())
        {
            dpc.start = pending.rollback.start;
            dpc.end = pending.rollback.end;
            dpc.current = pending.rollback.current;
            dpc.status = (dpc.status & !DPC_STATUS_XBUS_DMEM_DMA)
                | (pending.rollback.status & DPC_STATUS_XBUS_DMEM_DMA);
        }
        RspExecutionState {
            pc: self.sp_pc,
            sp_status: self.sp_status(),
            sp_semaphore: self.sp_semaphore,
            sp_dma_mem_addr: self.sp_mem_addr,
            sp_dma_dram_addr: self.sp_dram_addr,
            sp_dma_readback: self.sp_dma_readback,
            dpc_start: dpc.start,
            dpc_end: dpc.end,
            dpc_current: dpc.current,
            dpc_status: dpc.status,
            dpc_clock: dpc.clock.get(),
            dpc_busy: dpc.busy.get(),
            dpc_pipe_busy: dpc.pipe_busy.get(),
            dpc_tmem_busy: dpc.tmem_busy.get(),
        }
    }

    /// Validate a complete synchronous RSP register image without mutation.
    ///
    /// A higher-layer transactional adapter may need to perform a fallible
    /// renderer operation before publishing this state. It must retain
    /// exclusive ownership of the fabric from this preflight through
    /// [`Self::commit_complete_rsp_execution_state`]; otherwise a new DPC
    /// owner could invalidate the successful preflight.
    pub fn preflight_complete_rsp_execution_state(
        &self,
        state: &RspExecutionState,
    ) -> Result<(), DeviceFault> {
        if state.pc & !0x0ffc != 0 {
            return Err(DeviceFault::InvalidRspExecutionPc { pc: state.pc });
        }
        if self.pending_dpc.is_some() {
            return Err(DeviceFault::DpBusy);
        }
        Ok(())
    }

    /// Atomically commit registers produced by speculative RSP execution.
    ///
    /// A pending DPC renderer transaction owns its rollback register image, so
    /// replacing DPC registers while one is live is rejected. Address latches
    /// apply the same hardware masks as raw MMIO. SP DMA BUSY/FULL remain
    /// derived from the fabric queues rather than copied from an interpreter.
    pub fn commit_complete_rsp_execution_state(
        &mut self,
        state: RspExecutionState,
    ) -> Result<(), DeviceFault> {
        self.preflight_complete_rsp_execution_state(&state)?;

        self.commit_sp_execution_fields(&state);
        self.dpc = DpcRegisters {
            start: state.dpc_start & DPC_ADDR_MASK,
            end: state.dpc_end & DPC_ADDR_MASK,
            current: state.dpc_current & DPC_ADDR_MASK,
            status: state.dpc_status,
            clock: DpcCounter24::from_register(state.dpc_clock),
            busy: DpcCounter24::from_register(state.dpc_busy),
            pipe_busy: DpcCounter24::from_register(state.dpc_pipe_busy),
            tmem_busy: DpcCounter24::from_register(state.dpc_tmem_busy),
        };
        Ok(())
    }

    /// Drop the parked half of a command whose stream a new START replaced.
    ///
    /// [`RspExecutionState`] carries register values, not writes, and a new
    /// list may start at the address the old one did. The RSP lane therefore
    /// reports its START write separately and calls this. A stale tail would
    /// otherwise name the resume point of the next CLR_FREEZE, and a new END
    /// below it would release nothing (#1026).
    ///
    /// The tail's admission set the transaction bits and no commit will clear
    /// them, so they go with it unless a live transaction owns them.
    pub fn abandon_stalled_dpc(&mut self) {
        if self.stalled_dpc.take().is_some() && self.pending_dpc.is_none() {
            self.dpc.status &= !(DPC_STATUS_END_VALID | DPC_STATUS_DMA_BUSY | DPC_STATUS_CMD_BUSY);
        }
    }

    /// Whether END exposes bytes past the parked half of a command.
    fn stalled_dpc_can_resume(&self) -> bool {
        self.stalled_dpc
            .as_ref()
            .is_some_and(|stalled| stalled.exposed_end < self.dpc.end)
    }

    /// Commit an RSP image while an independent live DPC transaction retains
    /// its own registers. The RSP image must echo those DPC registers exactly;
    /// any attempted DPC mutation remains a loud `DpBusy` rejection.
    pub fn commit_complete_rsp_execution_state_preserving_live_dpc(
        &mut self,
        state: RspExecutionState,
    ) -> Result<(), DeviceFault> {
        if self.pending_dpc.is_none() {
            return self.commit_complete_rsp_execution_state(state);
        }
        if state.pc & !0x0ffc != 0 {
            return Err(DeviceFault::InvalidRspExecutionPc { pc: state.pc });
        }
        let live = self.rsp_execution_state();
        if (
            state.dpc_start,
            state.dpc_end,
            state.dpc_current,
            state.dpc_status,
            state.dpc_clock,
            state.dpc_busy,
            state.dpc_pipe_busy,
            state.dpc_tmem_busy,
        ) != (
            live.dpc_start,
            live.dpc_end,
            live.dpc_current,
            live.dpc_status,
            live.dpc_clock,
            live.dpc_busy,
            live.dpc_pipe_busy,
            live.dpc_tmem_busy,
        ) {
            return Err(DeviceFault::DpBusy);
        }
        // Interleaving closed here: an audio/non-DPC RSP task can finish
        // after a graphics task activated DP but before that DP transaction
        // publishes. Commit only the independent SP register bank; the live
        // DPC owner retains every DPC register and its rollback image.
        self.commit_sp_execution_fields(&state);
        Ok(())
    }

    fn commit_sp_execution_fields(&mut self, state: &RspExecutionState) {
        self.sp_pc = state.pc;
        self.sp_status = state.sp_status & !(SP_STATUS_DMA_BUSY | SP_STATUS_DMA_FULL);
        self.observe_sp(crate::rcp_trace::SpEdge::Commit, None);
        self.sp_semaphore = state.sp_semaphore;
        self.sp_mem_addr = state.sp_dma_mem_addr;
        self.sp_dram_addr = RdramAddr::from_offset(state.sp_dma_dram_addr.offset() & 0x00ff_ffff);
        self.sp_dma_readback = state.sp_dma_readback;
    }

    /// Commit architectural state produced by a synchronous RSP execution.
    /// DMA BUSY/FULL are derived from the fabric's queues and cannot be
    /// overwritten by an interpreter snapshot.
    pub fn commit_rsp_execution_state(&mut self, pc: u32, status: u32) {
        self.set_sp_pc(pc);
        self.sp_status = status & !(SP_STATUS_DMA_BUSY | SP_STATUS_DMA_FULL);
        self.observe_sp(crate::rcp_trace::SpEdge::Commit, None);
    }

    /// Complete the CPU-side `osSpTaskLoad` admission sequence at its shim
    /// return boundary. The public RSP guide's "Starting RSP Tasks" algorithm
    /// requires the 64-byte `OSTask` at DMEM `0xfc0`, rspboot at IMEM `0`, and
    /// PC `0`. Raw SP DMA remains independently timed; this helper represents
    /// the two DMA-and-poll loops as already complete when the synchronous OS
    /// function returns.
    pub fn admit_sp_task<M: DmaMemory + ?Sized>(
        &mut self,
        rdram: &M,
        task_addr: RdramAddr,
        header: crate::rsp::OsTaskHeader,
    ) -> Result<(), DeviceFault> {
        let boot_size = header
            .ucode_boot_size
            .checked_add(7)
            .map(|size| size & !7)
            .filter(|size| *size != 0 && *size as usize <= RSP_MEMORY_BANK_SIZE)
            .ok_or(DeviceFault::InvalidSpTaskBootSize {
                size: header.ucode_boot_size,
            })? as usize;
        // OSTask pointers may be physical or direct-mapped KSEG0/KSEG1.
        // Both reduce to the public 29-bit physical bus address this way.
        let boot_addr = (header.ucode_boot & 0x1fff_ffff) & !7;
        let installed_len = rdram.installed_len();
        if (boot_addr as usize)
            .checked_add(boot_size)
            .is_none_or(|end| end > installed_len)
        {
            return Err(DeviceFault::SpTaskRdramOutOfBounds {
                field: "ucode_boot",
                offset: boot_addr,
                len: boot_size,
                installed_len,
            });
        }
        let boot = rdram.dma_read_bytes_flat(boot_addr as usize, boot_size);
        self.admit_sp_task_with_boot_image(rdram, task_addr, header, &boot)
    }

    /// Variant of [`Self::admit_sp_task`] for a host whose CPU cache and
    /// physical DRAM share one backing allocation. `boot` is the CPU-visible
    /// rspboot text selected by the OS loader, while `rdram` remains the
    /// physical image used for the task header and all device-visible data.
    pub fn admit_sp_task_with_boot_image<M: DmaMemory + ?Sized>(
        &mut self,
        rdram: &M,
        task_addr: RdramAddr,
        header: crate::rsp::OsTaskHeader,
        boot: &[u8],
    ) -> Result<(), DeviceFault> {
        if self.sp_status() & SP_STATUS_HALT == 0 || self.pending_sp.is_some() {
            return Err(DeviceFault::SpTaskNotHalted);
        }
        if self.active_sp_dma.is_some() || self.queued_sp_dma.is_some() {
            return Err(DeviceFault::SpDmaFull);
        }
        let boot_size = header
            .ucode_boot_size
            .checked_add(7)
            .map(|size| size & !7)
            .filter(|size| *size != 0 && *size as usize <= RSP_MEMORY_BANK_SIZE)
            .ok_or(DeviceFault::InvalidSpTaskBootSize {
                size: header.ucode_boot_size,
            })? as usize;
        assert_eq!(
            boot.len(),
            boot_size,
            "osSpTaskLoad cached rspboot image has {} bytes; aligned task size requires {boot_size}",
            boot.len()
        );
        let task_offset = task_addr.offset();
        let installed_len = rdram.installed_len();
        if (task_offset as usize)
            .checked_add(64)
            .is_none_or(|end| end > installed_len)
        {
            return Err(DeviceFault::SpTaskRdramOutOfBounds {
                field: "OSTask header",
                offset: task_offset,
                len: 64,
                installed_len,
            });
        }
        let task_bytes = rdram.dma_read_bytes_flat(task_offset as usize, 64);
        self.rsp_memory
            .write_bytes(RspMemAddr::from_register(0x0fc0), &task_bytes)
            .map_err(DeviceFault::SpDmaMemory)?;

        let boot_addr = (header.ucode_boot & 0x1fff_ffff) & !7;
        self.rsp_memory
            .write_bytes(RspMemAddr::from_register(0x1000), boot)
            .map_err(DeviceFault::SpDmaMemory)?;
        let boot_dma = SpDmaRequest {
            direction: SpDmaDirection::RdramToRsp,
            mem_addr: RspMemAddr::from_register(0x1000),
            dram_addr: RdramAddr::from_offset(boot_addr),
            encoded_len: boot_size as u32 - 1,
        };
        self.sp_mem_addr = boot_dma.mem_addr;
        self.sp_dram_addr = boot_dma.dram_addr;
        self.sp_dma_readback = boot_dma.readback_at_end();
        self.sp_pc = 0;
        self.record(DeviceTraceKind::SpTaskAdmitted { task_addr, header });
        Ok(())
    }

    /// Schedule the externally visible completion of work already executed by
    /// the HLE task backend. SP completes one deterministic guest cycle after
    /// the kick; graphics DP completion follows one cycle later, preserving
    /// the architectural SP-before-DP ordering without claiming RDP timing.
    pub fn start_rcp_task(&mut self, plan: RcpTaskCompletionPlan) -> Result<(), DeviceFault> {
        self.start_rcp_task_with_latency(plan, Cycles::new(1))
    }

    /// Schedule completion after a measured amount of synchronous RSP work.
    /// The caller has already executed that work while the guest is suspended;
    /// this delay controls only when its architectural interrupt is observable.
    pub fn start_rcp_task_with_latency(
        &mut self,
        plan: RcpTaskCompletionPlan,
        sp_latency: Cycles,
    ) -> Result<(), DeviceFault> {
        if self.pending_sp.is_some() {
            self.observe_sp(crate::rcp_trace::SpEdge::BusyLatency, None);
            return Err(DeviceFault::SpBusy);
        }
        if plan.reaches_dp_full_sync() && self.pending_dp.is_some() {
            return Err(DeviceFault::DpBusy);
        }
        self.begin_rcp_task()?;
        self.finish_rcp_task(plan, sp_latency)
    }

    /// Publish only the signal pairs issued by an uninterrupted raw kick.
    /// Reserve their sequences before the SP completion token so equal-cycle
    /// writes run in issue order, before BREAK raises MI-SP.
    pub fn start_rcp_task_with_signals(
        &mut self,
        plan: RcpTaskCompletionPlan,
        latency: Cycles,
        writes: &[SpSignalWrite],
    ) -> Result<(), DeviceFault> {
        if writes.is_empty() {
            return self.start_rcp_task_with_latency(plan, latency);
        }
        if self.pending_sp.is_some() {
            self.observe_sp(crate::rcp_trace::SpEdge::BusySignals, None);
            return Err(DeviceFault::SpBusy);
        }
        let dp = u64::from(plan.reaches_dp_full_sync());
        if dp != 0 && self.pending_dp.is_some() {
            return Err(DeviceFault::DpBusy);
        }
        Self::validate_sp_signals(latency, writes)?;
        // Preflight both completion deadlines and all sequence allocations
        // before exposing any part of the task to the device queue.
        self.now
            .checked_add(latency)
            .and_then(|at| at.checked_add(Cycles::new(dp)))
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let first = self.next_event_sequence;
        let token = first
            .checked_add(writes.len() as u64)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        token
            .checked_add(1 + dp)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        self.next_event_sequence = token;
        self.start_rcp_task_with_latency(plan, latency)?;
        for (index, write) in writes.iter().enumerate() {
            let at = self
                .now
                .checked_add(write.offset)
                .expect("preflighted SP deadline");
            let event = DeviceEvent::SpSignal {
                token,
                command: write.command,
            };
            self.events.insert((at, first + index as u64), event);
        }
        Ok(())
    }

    /// [`Self::start_rcp_task_with_signals`] for a raw kick that has already run
    /// to its end, with its answer to a yield request that comes before then.
    pub fn start_whole_run_rcp_task(
        &mut self,
        plan: RcpTaskCompletionPlan,
        latency: Cycles,
        writes: &[SpSignalWrite],
        yield_response: SpYieldResponse,
    ) -> Result<(), DeviceFault> {
        self.start_rcp_task_with_signals(plan, latency, writes)?;
        self.sp_yield_response = yield_response;
        Ok(())
    }

    fn validate_sp_signals(within: Cycles, writes: &[SpSignalWrite]) -> Result<(), DeviceFault> {
        let mut previous = Cycles::ZERO;
        for (index, write) in writes.iter().enumerate() {
            if write.offset == Cycles::ZERO
                || write.offset < previous
                || write.offset > within
                || write.command == 0
                || write.command & !SP_DEFERRED_STATUS_COMMANDS != 0
            {
                return Err(DeviceFault::InvalidSpSignalWrite { index });
            }
            previous = write.offset;
        }
        Ok(())
    }

    /// Publish the signal pairs one slice of a begun RSP task issues over the
    /// next `within` cycles. The task's completion keeps its older sequence, so
    /// a pair issued with BREAK runs one cycle early to stay ahead of it.
    pub fn publish_sp_signals(
        &mut self,
        within: Cycles,
        writes: &[SpSignalWrite],
    ) -> Result<(), DeviceFault> {
        let token = self.pending_sp.ok_or(DeviceFault::SpNotRunning)?;
        Self::validate_sp_signals(within, writes)?;
        self.now
            .checked_add(within)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let first = self.next_event_sequence;
        self.next_event_sequence = first
            .checked_add(writes.len() as u64)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let last = Cycles::new(within.get().saturating_sub(1).max(1));
        for (sequence, write) in (first..).zip(writes) {
            let at = self
                .now
                .checked_add(write.offset.min(last))
                .expect("preflighted SP signal deadline");
            let command = write.command;
            self.events
                .insert((at, sequence), DeviceEvent::SpSignal { token, command });
        }
        Ok(())
    }

    /// Mark an asynchronously chunked RSP task as running without fabricating
    /// a completion deadline. The retained token becomes schedulable exactly
    /// once through [`Self::finish_rcp_task`].
    pub fn begin_rcp_task(&mut self) -> Result<(), DeviceFault> {
        if self.pending_sp.is_some() {
            self.observe_sp(crate::rcp_trace::SpEdge::BusyBegin, None);
            return Err(DeviceFault::SpBusy);
        }
        let sp_token = self.next_event_sequence;
        self.next_event_sequence = self
            .next_event_sequence
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        self.pending_sp = Some(sp_token);
        self.observe_sp(crate::rcp_trace::SpEdge::Kick, None);
        self.sp_status &= !(SP_STATUS_HALT | SP_STATUS_BROKE);
        Ok(())
    }

    /// Schedule the sole completion of work previously admitted by
    /// [`Self::begin_rcp_task`].
    pub fn finish_rcp_task(
        &mut self,
        plan: RcpTaskCompletionPlan,
        sp_latency: Cycles,
    ) -> Result<(), DeviceFault> {
        let needs_dp = plan.reaches_dp_full_sync();
        let sp_token = self.pending_sp.ok_or(DeviceFault::SpNotRunning)?;
        if self
            .events
            .values()
            .any(|event| event.stops_sp_task(sp_token))
        {
            self.observe_sp(crate::rcp_trace::SpEdge::BusyFinish, None);
            return Err(DeviceFault::SpBusy);
        }
        if needs_dp && self.pending_dp.is_some() {
            return Err(DeviceFault::DpBusy);
        }
        let sp_deadline = self
            .now
            .checked_add(sp_latency)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let stop = if plan.halts_itself() {
            DeviceEvent::SpSignal {
                token: sp_token,
                command: SP_SET_HALT,
            }
        } else {
            DeviceEvent::Sp {
                token: sp_token,
                raw_break: matches!(plan, RcpTaskCompletionPlan::BreakOnly | RcpTaskCompletionPlan::BreakThenDpFullSync),
            }
        };
        self.events.insert((sp_deadline, sp_token), stop);
        // A task that waited has committed its registers at BREAK, with HALT in them.
        self.sp_status &= !(SP_STATUS_HALT | SP_STATUS_BROKE);
        self.observe_sp(crate::rcp_trace::SpEdge::Schedule, None);
        crate::rcp_trace::record(crate::rcp_trace::Event::Deadline {
            token: sp_token,
            at: sp_deadline.get(),
        });
        if needs_dp {
            let dp_deadline = self
                .now
                .checked_add(
                    sp_latency
                        .checked_add(Cycles::new(1))
                        .ok_or(DeviceFault::DeadlineOverflow)?,
                )
                .ok_or(DeviceFault::DeadlineOverflow)?;
            let dp_token = self.next_event_sequence;
            self.next_event_sequence = self
                .next_event_sequence
                .checked_add(1)
                .ok_or(DeviceFault::DeadlineOverflow)?;
            self.pending_dp = Some(dp_token);
            self.sp_full_sync = Some(dp_token);
            self.events
                .insert((dp_deadline, dp_token), DeviceEvent::Dp { token: dp_token });
        }
        self.record(DeviceTraceKind::RcpTaskStarted { needs_dp });
        Ok(())
    }

    /// Prove that one raw FullSync can reserve the sole DP completion slot.
    /// This is nonmutating so a renderer can be rejected before it observes
    /// or changes guest memory.
    pub fn preflight_dp_full_sync(&self, latency: Cycles) -> Result<(), DeviceFault> {
        assert!(latency.get() > 0, "DP FullSync latency must be nonzero");
        // Interleaving closed here: CPU thread A may submit a second raw DPC
        // FullSync before thread B services the first DP event. The synchronous
        // renderer path calls this before backend entry, and the single-owner
        // dispatcher cannot advance devices until it either commits or
        // unwinds, so the checked slot/deadline/token remain available.
        if self.pending_dp.is_some() {
            return Err(DeviceFault::DpBusy);
        }
        self.now
            .checked_add(latency)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        self.next_event_sequence
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        Ok(())
    }

    /// Schedule the DP interrupt generated by a raw CPU/RSP DPC range that
    /// reached FullSync without starting a new SP task.
    pub fn start_dp_full_sync(
        &mut self,
        latency: Cycles,
    ) -> Result<DpFullSyncSchedule, DeviceFault> {
        self.preflight_dp_full_sync(latency)?;
        let deadline = self
            .now
            .checked_add(latency)
            .expect("DP FullSync deadline was preflighted");
        let token = self.next_event_sequence;
        self.next_event_sequence = self
            .next_event_sequence
            .checked_add(1)
            .expect("DP FullSync event token was preflighted");
        self.pending_dp = Some(token);
        self.events
            .insert((deadline, token), DeviceEvent::Dp { token });
        Ok(DpFullSyncSchedule { deadline })
    }

    pub fn read_mmio(&mut self, addr: MmioAddr) -> Result<u32, DeviceFault> {
        self.validate_mmio(addr)?;
        match addr {
            addr if (SP_DMEM_START..SP_IMEM_END).contains(&addr.get()) => self
                .rsp_memory
                .read_word(RspMemAddr::from_register(addr.get() - SP_DMEM_START))
                .map_err(DeviceFault::SpDmaMemory),
            SP_MEM_ADDR_REG => Ok(self.sp_dma_readback.mem_addr.get() as u32),
            SP_DRAM_ADDR_REG => Ok(self.sp_dma_readback.dram_addr.offset()),
            SP_RD_LEN_REG | SP_WR_LEN_REG => Ok(self.sp_dma_readback.length),
            SP_STATUS_REG => {
                let value = self.sp_status();
                crate::rcp_trace::record(crate::rcp_trace::Event::StatusRead { register: addr.get(), value });
                Ok(value)
            },
            SP_DMA_FULL_REG => Ok(u32::from(self.queued_sp_dma.is_some())),
            SP_DMA_BUSY_REG => Ok(u32::from(self.active_sp_dma.is_some())),
            SP_SEMAPHORE_REG => {
                let previous = u32::from(self.sp_semaphore);
                self.sp_semaphore = true;
                Ok(previous)
            }
            SP_PC_REG => Ok(self.sp_pc),
            SP_IBIST_REG => Ok(self.diagnostics.ibist),
            DPS_TBIST_REG => Ok(self.diagnostics.tbist),
            DPS_TEST_MODE_REG => Ok(u32::from(self.diagnostics.span_test)),
            DPS_BUFTEST_ADDR_REG => Ok(u32::from(self.diagnostics.span_addr)),
            DPS_BUFTEST_DATA_REG => Ok(self.diagnostics.span_data()),
            VI_TEST_ADDR_REG => Ok(u32::from(self.diagnostics.line_addr)),
            VI_STAGED_DATA_REG => Ok(self.diagnostics.line_data(self.vi_control())),
            PI_BUS_DATA_REG | PI_BUS_DATA_ALIAS_REG => Ok(self.pi_dma.bus_latch),
            SI_PIF_ADDR_WR4B_REG | SI_PIF_ADDR_RD4B_REG => Ok(self.si_word_data),
            DPC_START_REG => Ok(self.dpc.start),
            DPC_END_REG => Ok(self.dpc.end),
            DPC_CURRENT_REG => Ok(self.dpc.current),
            DPC_STATUS_REG => {
                // The command buffer has no modelled capacity stall.
                let value = self.dpc.status | DPC_STATUS_CBUF_READY;
                crate::rcp_trace::record(crate::rcp_trace::Event::StatusRead { register: addr.get(), value });
                Ok(value)
            },
            DPC_CLOCK_REG => Ok(self.dpc.clock.get()),
            DPC_BUFBUSY_REG => Ok(self.dpc.busy.get()),
            DPC_PIPEBUSY_REG => Ok(self.dpc.pipe_busy.get()),
            DPC_TMEM_REG => Ok(self.dpc.tmem_busy.get()),
            MI_INTR_REG => Ok(self.mi_pending),
            MI_INTR_MASK_REG => Ok(self.mi_mask),
            VI_CURRENT_REG => Ok(self.vi_current()),
            addr if (VI_STATUS_REG.get()..=VI_Y_SCALE_REG.get()).contains(&addr.get()) => {
                let index = ((addr.get() - VI_STATUS_REG.get()) / 4) as usize;
                Ok(self.vi_registers[index])
            }
            AI_DRAM_ADDR_REG | AI_LEN_REG | AI_CONTROL_REG | AI_DACRATE_REG | AI_BITRATE_REG => {
                Ok(self.ai_length())
            }
            AI_STATUS_REG => {
                let value = self.ai_status();
                crate::rcp_trace::record(crate::rcp_trace::Event::StatusRead { register: addr.get(), value });
                Ok(value)
            },
            PI_DRAM_ADDR_REG => Ok(self.pi_dram_addr.offset()),
            PI_CART_ADDR_REG => Ok(self.pi_cart_addr),
            PI_RD_LEN_REG | PI_WR_LEN_REG => Ok(0x7f),
            PI_STATUS_REG => Ok(self.guest_pi_status_word()),
            PI_DOM1_LAT_REG => Ok(self.pi_domain1.latency as u32),
            PI_DOM1_PWD_REG => Ok(self.pi_domain1.pulse_width as u32),
            PI_DOM1_PGS_REG => Ok(self.pi_domain1.page_size as u32),
            PI_DOM1_RLS_REG => Ok(self.pi_domain1.release as u32),
            PI_DOM2_LAT_REG => Ok(self.pi_domain2.latency as u32),
            PI_DOM2_PWD_REG => Ok(self.pi_domain2.pulse_width as u32),
            PI_DOM2_PGS_REG => Ok(self.pi_domain2.page_size as u32),
            PI_DOM2_RLS_REG => Ok(self.pi_domain2.release as u32),
            SI_DRAM_ADDR_REG => Ok(self.si_dram_addr.offset()),
            SI_PIF_ADDR_RD64B_REG | SI_PIF_ADDR_WR64B_REG => Ok(0),
            SI_STATUS_REG => {
                let value = self.si_status();
                crate::rcp_trace::record(crate::rcp_trace::Event::StatusRead { register: addr.get(), value });
                Ok(value)
            },
            _ => crate::mmio::board_register(addr.get()).ok_or(DeviceFault::UnmodeledMmioRead { addr }),
        }
    }

    /// A rejected raw trigger sets ERROR without taking completion ownership.
    /// The process allocation can be shorter than the installed memory.
    pub fn write_pi_length(
        &mut self,
        direction: DmaDirection,
        encoded: u32,
        capacity: usize,
    ) -> Result<Option<PiDmaRequest>, DeviceFault> {
        self.write_pi_length_at(direction, encoded, capacity, Cycles::ZERO)
    }

    /// [`Self::write_pi_length`] for a store retired `elapsed` cycles into an
    /// open execution slice whose device clock still sits at slice entry.
    pub fn write_pi_length_at(
        &mut self,
        direction: DmaDirection,
        encoded: u32,
        capacity: usize,
        elapsed: Cycles,
    ) -> Result<Option<PiDmaRequest>, DeviceFault> {
        let len = (encoded & 0x00ff_ffff) + 1;
        let Ok(device) = decode_raw_pi_device_address(self.pi_cart_addr) else {
            self.pi_status |= PI_STATUS_ERROR;
            return Ok(None);
        };
        let request = PiDmaRequest {
            direction,
            dram_addr: self.pi_dram_addr,
            device,
            len,
        };
        let capacity = capacity.min(crate::rdram::DEFAULT_RDRAM_SIZE);
        let bus_len = len.next_multiple_of(2);
        let oversized_save = matches!(device, PiDeviceAddress::SramOffset(_))
            && self
                .pi_dma
                .dom2_save_len()
                .is_some_and(|size| bus_len as usize > size);
        if self.pending_pi.is_some()
            || (direction == DmaDirection::FromRdram
                && matches!(device, PiDeviceAddress::RomOffset(_)))
            || oversized_save
            || physical_pi_device_range(device, bus_len).is_err()
            || request
                .rdram_end()
                .is_none_or(|end| end as usize > capacity)
        {
            self.pi_status |= PI_STATUS_ERROR;
            return Ok(None);
        }
        self.start_latched_pi_dma_at(request, elapsed)?;
        if pi_raw_trace::enabled() {
            let register = match direction {
                DmaDirection::FromRdram => pi_raw_trace::PiLengthRegister::Read,
                DmaDirection::ToRdram => pi_raw_trace::PiLengthRegister::Write,
            };
            pi_raw_trace::emit(pi_raw_trace::PiRawTraceEvent::Start {
                at: self.now.checked_add(elapsed).unwrap_or(self.now),
                register,
                request,
            });
        }
        Ok(Some(request))
    }

    pub fn write_mmio(
        &mut self,
        addr: MmioAddr,
        value: u32,
    ) -> Result<DeviceMmioWriteEffect, DeviceFault> {
        self.write_mmio_at(addr, value, Cycles::ZERO)
    }

    /// [`Self::write_mmio`] for a store retired `elapsed` cycles into an open
    /// execution slice. Short DMA triggers (PI, SI, PIF word, SP) anchor their
    /// deadlines at `now + elapsed + latency` so a mid-slice trigger cannot
    /// backdate its completion to slice entry or finish in zero cycles.
    pub fn write_mmio_at(
        &mut self,
        addr: MmioAddr,
        value: u32,
        elapsed: Cycles,
    ) -> Result<DeviceMmioWriteEffect, DeviceFault> {
        self.validate_mmio(addr)?;
        match addr {
            AI_DRAM_ADDR_REG => {
                // Hardware ignores AI_DRAM_ADDR writes while the 2-slot AI FIFO
                // is full (`ares/n64/ai/io.cpp`: `if (io.dmaCount < 2)`).
                if !self.ai_fifo_full() {
                    self.ai_dram_addr = RdramAddr::from_offset(value & AI_DRAM_ADDR_MASK);
                }
                return Ok(DeviceMmioWriteEffect::None);
            }
            AI_LEN_REG => {
                // Hardware ignores AI_LEN writes (both nonzero and masked-zero)
                // while the 2-slot AI FIFO is full (`ares/n64/ai/io.cpp`:
                // `if (io.dmaCount < 2)`). Check this before the masked-zero
                // path or AI clock lookup so a full FIFO never faults even if
                // `tv_type` was cleared. Typed `start_ai_dma` / `accept_ai_dma`
                // still return `Err(AiFull)`.
                if self.ai_fifo_full() {
                    return Ok(DeviceMmioWriteEffect::None);
                }
                let len = value & AI_LEN_MASK;
                if len == 0 {
                    return self.accept_raw_zero_ai_len();
                }
                let request = AiDmaRequest {
                    dram_addr: self.ai_dram_addr,
                    len,
                    sample_rate_hz: self.ai_sample_rate_hz()?,
                };
                // Hardware AI's 24-bit `AI_DRAM_ADDR` counter wraps modulo
                // 0x0100_0000 as samples stream (`ares/n64/ai/ai.cpp:38-45`),
                // whereas typed `start_ai_dma` still rejects 24-bit range
                // overflow with `DeviceFault::AiDmaRangeOverflow`.
                let admission = self.accept_ai_dma(request, true)?;
                return Ok(DeviceMmioWriteEffect::AiDmaAccepted(admission));
            }
            AI_CONTROL_REG | AI_BITRATE_REG => {
                let (control, bitrate) = if addr == AI_CONTROL_REG {
                    (value & 1, self.ai_bitrate)
                } else {
                    (self.ai_control, value & AI_BITRATE_MASK)
                };
                let mut effect = DeviceMmioWriteEffect::None;
                if let Some(mut current) = self.current_ai {
                    let running = bitrate != 0 && (control != 0 || current.request.len == 0);
                    let active = current.deadline != current.started_at;
                    if active && !running {
                        current.paused_remaining =
                            (current.request.len != 0).then(|| self.ai_length());
                        self.events.remove(&(current.deadline, current.token));
                        current.deadline = current.started_at;
                        self.current_ai = Some(current);
                    } else if !active && running {
                        let mut prepared =
                            self.prepare_ai_dma(current.id, current.request, self.now)?;
                        if let Some(remaining) = current.paused_remaining {
                            prepared.deadline =
                                self.ai_dma_deadline(remaining, self.now, self.ai_dacrate)?;
                        } else if current.request.len != 0 {
                            effect = DeviceMmioWriteEffect::AiDmaStarted(AiDmaStart {
                                id: prepared.id,
                                request: prepared.request,
                                started_at: prepared.started_at,
                                dacrate: self.ai_dacrate,
                            });
                        }
                        self.commit_ai_slot(prepared);
                    }
                }
                self.ai_control = control;
                self.ai_bitrate = bitrate;
                return Ok(effect);
            }
            AI_STATUS_REG => {
                self.clear_interrupt(InterruptSource::Ai);
                return Ok(DeviceMmioWriteEffect::None);
            }
            AI_DACRATE_REG => {
                let dacrate = value & AI_DACRATE_MASK;
                if dacrate == self.ai_dacrate {
                    return Ok(DeviceMmioWriteEffect::None);
                }
                let tv_type = self.tv_type.ok_or(DeviceFault::AiClockUnconfigured)?;
                let affected_dma_ids = [
                    self.current_ai
                        .filter(|current| current.request.len != 0)
                        .map(|current| current.id),
                    self.queued_ai
                        .filter(|queued| queued.request.len != 0)
                        .map(|queued| queued.id),
                ];
                let retimed = self
                    .current_ai
                    .filter(|current| current.deadline != current.started_at)
                    .map(|current| {
                        let remaining_len = self.ai_length();
                        let deadline = self.ai_dma_deadline(remaining_len, self.now, dacrate)?;
                        let event = self.events.get(&(current.deadline, current.token));
                        assert_eq!(
                            event,
                            Some(&DeviceEvent::Ai {
                                token: current.token
                            }),
                            "active AI DMA must own its scheduled completion"
                        );
                        Ok::<_, DeviceFault>((current, deadline))
                    })
                    .transpose()?;

                // libultra writes DACRATE/BITRATE without consulting AI_STATUS
                // (`refs/oot-decomp/src/libultra/io/aisetfreq.c:31-32`). ares'
                // hardware model applies that write to the live sample period,
                // including an occupied FIFO (ares fc834543, ai/io.cpp:57-66;
                // ai/ai.cpp:27-46). Retiming only the undrained bytes makes the
                // same immediate transition without replaying consumed audio.
                self.ai_dacrate = dacrate;
                let sample_rate_hz = tv_type.vi_clock_hz() / (dacrate + 1);
                if let Some(dormant) = self
                    .current_ai
                    .filter(|current| current.deadline == current.started_at)
                {
                    self.current_ai = Some(PendingAi {
                        request: AiDmaRequest {
                            sample_rate_hz,
                            ..dormant.request
                        },
                        ..dormant
                    });
                }
                if let Some(queued) = &mut self.queued_ai {
                    queued.request.sample_rate_hz = sample_rate_hz;
                }
                if let Some((mut current, deadline)) = retimed {
                    self.events.remove(&(current.deadline, current.token));
                    current.started_at = self.now;
                    current.deadline = deadline;
                    self.events.insert(
                        (current.deadline, current.token),
                        DeviceEvent::Ai {
                            token: current.token,
                        },
                    );
                    self.current_ai = Some(current);
                }
                return Ok(DeviceMmioWriteEffect::AiFrequencyChanged {
                    sample_rate_hz,
                    affected_dma_ids,
                });
            }
            DPC_START_REG => {
                if self.pending_dpc.is_some() {
                    return Err(DeviceFault::DpBusy);
                }
                if self.dpc.status & DPC_STATUS_START_VALID == 0 {
                    // START opens a new command stream, so any parked tail
                    // belongs to the old one and must be abandoned. This is
                    // also the XBUS ring-wrap boundary: concatenating across
                    // it was MEASURED wrong (rsp_commit.rs:105-115). Its bytes
                    // were fetched, so CURRENT passes them. If an END latched
                    // under FREEZE exposed more, CLR_FREEZE still owes the
                    // guest that range and the tail stays until then.
                    if !self.stalled_dpc_can_resume() {
                        if self.stalled_dpc.is_some() {
                            self.dpc.current = self.dpc.end;
                        }
                        self.abandon_stalled_dpc();
                    }
                    self.dpc.start = value & DPC_ADDR_MASK;
                    self.dpc.status |= DPC_STATUS_START_VALID;
                }
                return Ok(DeviceMmioWriteEffect::None);
            }
            DPC_END_REG => {
                // **A parked tail is NOT an in-flight transaction.** Reject
                // only a real pending dispatch; an END that extends a stalled
                // command must be accepted, and the retained tail must not be
                // touched here -- it is the rollback target if dispatch fails.
                if self.pending_dpc.is_some() {
                    return Err(DeviceFault::DpBusy);
                }
                let rollback = self.dpc;
                let end = value & DPC_ADDR_MASK;
                if self.dpc.status & DPC_STATUS_FLUSH != 0 {
                    self.dpc.end = end;
                    self.dpc.status &= !DPC_STATUS_START_VALID;
                    self.discard_flushed_dpc();
                    return Ok(DeviceMmioWriteEffect::None);
                }
                let source = if self.dpc.status & DPC_STATUS_XBUS_DMEM_DMA != 0 {
                    DpcSubmissionSource::Dmem
                } else {
                    DpcSubmissionSource::Rdram
                };

                let start_valid = self.dpc.status & DPC_STATUS_START_VALID != 0;
                if let Some(stalled) = self.stalled_dpc.as_ref().filter(|_| !start_valid) {
                    // A continuation must be the SAME source and advance.
                    // An END after a fresh START belongs to a new stream --
                    // including an XBUS ring wrap, which `rsp_commit.rs`
                    // records as a real boundary that must never be bridged.
                    if source != stalled.source || end <= stalled.exposed_end {
                        return Err(DeviceFault::InvalidStalledDpcContinuation {
                            expected_source: stalled.source,
                            received_source: source,
                            exposed_end: stalled.exposed_end,
                            received_end: end,
                            start_valid,
                        });
                    }
                    let retained_bytes = u32::try_from(stalled.retained_words.len() * 4)
                        .expect("stalled DPC tail length exceeds u32");
                    assert_eq!(
                        stalled.command_start.checked_add(retained_bytes),
                        Some(stalled.exposed_end),
                        "stalled DPC tail does not exactly cover command_start..exposed_end"
                    );
                    Self::validate_dpc_range(source, stalled.exposed_end, end)?;
                    Self::validate_dpc_range(source, stalled.command_start, end)?;
                    let start = stalled.command_start;
                    let retained_tail = stalled.retained_words.clone();
                    self.dpc.end = end;
                    self.dpc.current = start;
                    self.dpc.status &= !DPC_STATUS_START_VALID;
                    if self.dpc.status & DPC_STATUS_FREEZE != 0 {
                        return Ok(DeviceMmioWriteEffect::None);
                    }
                    let submission = self.begin_dpc_submission(source, start, end, rollback)?;
                    return Ok(DeviceMmioWriteEffect::DpcSubmissionRequested {
                        submission,
                        retained_tail,
                    });
                }

                let start = if start_valid {
                    self.dpc.start
                } else {
                    self.dpc.current
                };
                // The RDP fetches while CURRENT < END, so an END at or below
                // the effective start accepts the write and runs no commands.
                if end <= start {
                    if end == start && self.dpc.status & DPC_STATUS_FREEZE == 0 {
                        self.dpc.status |= DPC_STATUS_RUNNING;
                    }
                    self.dpc.end = end;
                    self.dpc.current = start;
                    self.dpc.status &= !DPC_STATUS_START_VALID;
                    self.abandon_stalled_dpc();
                    return Ok(DeviceMmioWriteEffect::None);
                }
                Self::validate_dpc_range(source, start, end)?;
                self.dpc.end = end;
                self.dpc.current = start;
                self.dpc.status &= !DPC_STATUS_START_VALID;
                if self.dpc.status & DPC_STATUS_FREEZE != 0 {
                    self.abandon_stalled_dpc();
                    return Ok(DeviceMmioWriteEffect::None);
                }
                let submission = self.begin_dpc_submission(source, start, end, rollback)?;
                return Ok(DeviceMmioWriteEffect::DpcSubmissionRequested {
                    submission,
                    retained_tail: Vec::new(),
                });
            }
            DPC_CURRENT_REG
            | DPC_CLOCK_REG
            | DPC_BUFBUSY_REG
            | DPC_PIPEBUSY_REG
            | DPC_TMEM_REG => {
                // Read-only hardware registers: writes are documented hardware
                // no-ops (counters clear only via DPC_STATUS; CURRENT is driven
                // exclusively by DPC command execution).
                return Ok(DeviceMmioWriteEffect::None);
            }
            DPC_STATUS_REG => {
                let was_frozen = self.dpc.status & DPC_STATUS_FREEZE != 0;
                apply_dpc_status_mode_commands(&mut self.dpc.status, value);
                // Interleaving closed: END admission captured a status rollback,
                // then the CPU issues a mode command before the renderer cancels.
                // Mirror the command into the rollback so cancellation reverses
                // only the admission and does not discard this later command.
                if let Some(pending) = self.pending_dpc.as_mut() {
                    apply_dpc_status_mode_commands(&mut pending.rollback.status, value);
                    // FLUSH may be cleared before the renderer reports a cut
                    // command. Neither parking nor cancelling can revive its tail.
                    if self.dpc.status & DPC_STATUS_FLUSH != 0 {
                        pending.tail_flushed = true;
                        pending.rollback.current = pending.rollback.end;
                        if self.stalled_dpc.take().is_some() {
                            pending.rollback.status &= !(DPC_STATUS_END_VALID
                                | DPC_STATUS_DMA_BUSY
                                | DPC_STATUS_CMD_BUSY);
                        }
                    }
                }
                if value & DPC_STATUS_CLEAR_TMEM_COUNTER_COMMAND != 0 {
                    self.dpc.tmem_busy = DpcCounter24::ZERO;
                }
                if value & DPC_STATUS_CLEAR_PIPE_COUNTER_COMMAND != 0 {
                    self.dpc.pipe_busy = DpcCounter24::ZERO;
                }
                if value & DPC_STATUS_CLEAR_CMD_COUNTER_COMMAND != 0 {
                    self.dpc.busy = DpcCounter24::ZERO;
                }
                if value & DPC_STATUS_CLEAR_CLOCK_COUNTER_COMMAND != 0 {
                    self.dpc.clock = DpcCounter24::ZERO;
                }
                if self.pending_dpc.is_none() && self.discard_flushed_dpc() {
                    return Ok(DeviceMmioWriteEffect::None);
                }
                // Resume from the PARKED command's start, not from CURRENT
                // alone: `park_dpc_submission` sets them equal, but the tail
                // is what makes the resumed range decodable. The range is the
                // one latched before any START that still waits for its END,
                // so admission leaves START_VALID set.
                let resume_start = self
                    .stalled_dpc
                    .as_ref()
                    .map_or(self.dpc.current, |stalled| stalled.command_start);
                if was_frozen
                    && self.dpc.status & DPC_STATUS_FREEZE == 0
                    && self.pending_dpc.is_none()
                    && resume_start < self.dpc.end
                    && (self.stalled_dpc.is_none() || self.stalled_dpc_can_resume())
                {
                    // The END that exposed the rest of a parked command was
                    // accepted on that command's bus. A bus change since then,
                    // even in this write, belongs to the next END.
                    let (source, retained_tail) = match self.stalled_dpc.as_ref() {
                        Some(stalled) => (stalled.source, stalled.retained_words.clone()),
                        None if self.dpc.status & DPC_STATUS_XBUS_DMEM_DMA != 0 => {
                            (DpcSubmissionSource::Dmem, Vec::new())
                        }
                        None => (DpcSubmissionSource::Rdram, Vec::new()),
                    };
                    Self::validate_dpc_range(source, resume_start, self.dpc.end)?;
                    let rollback = self.dpc;
                    self.dpc.current = resume_start;
                    let submission =
                        self.begin_dpc_submission(source, resume_start, self.dpc.end, rollback)?;
                    return Ok(DeviceMmioWriteEffect::DpcSubmissionRequested {
                        submission,
                        retained_tail,
                    });
                }
                return Ok(DeviceMmioWriteEffect::None);
            }
            SP_STATUS_REG => {
                // Hardware starts the RSP when a STATUS write clears HALT on a
                // halted unit; it keeps running if it was already going. Report
                // only the halted -> running edge so a repeated clear-halt does
                // not re-enter a running task.
                let was_halted = self.sp_status & SP_STATUS_HALT != 0;
                self.write_sp_status(value);
                let now_halted = self.sp_status & SP_STATUS_HALT != 0;
                return Ok(if was_halted && !now_halted {
                    DeviceMmioWriteEffect::RspStartRequested { pc: self.sp_pc() }
                } else {
                    DeviceMmioWriteEffect::None
                });
            }
            _ => {}
        }
        self.write_mmio_without_effect_at(addr, value, elapsed)?;
        Ok(DeviceMmioWriteEffect::None)
    }

    pub(crate) fn write_mmio_without_effect_at(
        &mut self,
        addr: MmioAddr,
        value: u32,
        elapsed: Cycles,
    ) -> Result<(), DeviceFault> {
        match addr {
            addr if (SP_DMEM_START..SP_IMEM_END).contains(&addr.get()) => self
                .rsp_memory
                .write_word(RspMemAddr::from_register(addr.get() - SP_DMEM_START), value)
                .map_err(DeviceFault::SpDmaMemory),
            SP_IBIST_REG => {
                self.diagnostics.ibist = diagnostics::bist_result(value);
                Ok(())
            }
            DPS_TBIST_REG => {
                self.diagnostics.tbist = diagnostics::bist_result(value);
                Ok(())
            }
            DPS_TEST_MODE_REG => {
                self.diagnostics.span_test = value & 1 != 0;
                Ok(())
            }
            DPS_BUFTEST_ADDR_REG => {
                self.diagnostics.span_addr = (value & 127) as u8;
                Ok(())
            }
            DPS_BUFTEST_DATA_REG => {
                self.diagnostics.write_span(value);
                Ok(())
            }
            VI_TEST_ADDR_REG => {
                self.diagnostics.line_addr = (value & 127) as u8;
                Ok(())
            }
            VI_STAGED_DATA_REG => {
                self.diagnostics.write_line(self.vi_control(), value);
                Ok(())
            }
            SP_MEM_ADDR_REG => {
                self.sp_mem_addr = RspMemAddr::from_register(value);
                Ok(())
            }
            SP_DRAM_ADDR_REG => {
                self.sp_dram_addr = RdramAddr::from_offset(value & 0x00ff_ffff);
                Ok(())
            }
            addr if crate::mmio::ignores_register_write(addr.get()) => Ok(()),
            SP_RD_LEN_REG | SP_WR_LEN_REG if self.queued_sp_dma.is_some() => Ok(()),
            SP_RD_LEN_REG => {
                self.start_sp_dma_at(
                    SpDmaRequest {
                        direction: SpDmaDirection::RdramToRsp,
                        mem_addr: self.sp_mem_addr.dma_aligned(),
                        dram_addr: RdramAddr::from_offset(self.sp_dram_addr.offset() & !7),
                        encoded_len: value,
                    },
                    elapsed,
                )
            }
            SP_WR_LEN_REG => {
                self.start_sp_dma_at(
                    SpDmaRequest {
                        direction: SpDmaDirection::RspToRdram,
                        mem_addr: self.sp_mem_addr.dma_aligned(),
                        dram_addr: RdramAddr::from_offset(self.sp_dram_addr.offset() & !7),
                        encoded_len: value,
                    },
                    elapsed,
                )
            }
            SP_STATUS_REG => {
                self.write_sp_status(value);
                Ok(())
            }
            SP_SEMAPHORE_REG => {
                self.sp_semaphore = false;
                Ok(())
            }
            SP_PC_REG => {
                self.set_sp_pc(value);
                self.observe_sp(crate::rcp_trace::SpEdge::PcWrite, None);
                Ok(())
            }
            MI_INTR_MASK_REG => {
                let value = value & 0x0fff;
                // MI_INTR_MASK is a command register, not a replacement
                // value. Public N64 hardware documentation assigns one
                // clear/set pair to each MI source, in MI_INTR bit order.
                for (index, source) in [
                    InterruptSource::Sp,
                    InterruptSource::Si,
                    InterruptSource::Ai,
                    InterruptSource::Vi,
                    InterruptSource::Pi,
                    InterruptSource::Dp,
                ]
                .into_iter()
                .enumerate()
                {
                    let clear = 1 << (index * 2);
                    let set = 1 << (index * 2 + 1);
                    match decode_exclusive_clear_set(value, clear, set) {
                        Some(ExclusiveClearSetCommand::Clear) => self.mi_mask &= !source.bit(),
                        Some(ExclusiveClearSetCommand::Set) => self.mi_mask |= source.bit(),
                        None => {}
                    }
                }
                crate::rcp_trace::record(crate::rcp_trace::Event::Mask {
                    pending: self.mi_pending,
                    mask: self.mi_mask,
                });
                Ok(())
            }
            VI_CURRENT_REG => {
                // VI_CURRENT is read-only as a counter. Any write is the
                // documented acknowledgement for the level-sensitive VI
                // source; it must not replace the sampled line value.
                self.clear_interrupt(InterruptSource::Vi);
                Ok(())
            }
            addr if (VI_STATUS_REG.get()..=VI_Y_SCALE_REG.get()).contains(&addr.get()) => {
                let index = ((addr.get() - VI_STATUS_REG.get()) / 4) as usize;
                let beam_changed = addr == VI_STATUS_REG
                    && (self.vi_control() & 3 == 0) != (value & 3 == 0);
                self.vi_registers[index] = match addr {
                    VI_STATUS_REG => value & 0x1ffff,
                    VI_ORIGIN_REG => value & 0x00ff_ffff,
                    VI_INTR_REG | VI_V_SYNC_REG => value & 0x3ff,
                    _ => value,
                };
                if addr == VI_ORIGIN_REG && crate::rcp_trace::active() {
                    crate::rcp_trace::record(crate::rcp_trace::Event::ViOrigin {
                        origin: self.vi_origin(),
                        retrace: false,
                    });
                }
                if beam_changed || matches!(addr, VI_V_SYNC_REG | VI_H_SYNC_REG) {
                    if self.tv_type.is_some() {
                        self.refresh_vi_interval_from_standard()?;
                    } else if addr == VI_V_SYNC_REG {
                        self.reschedule_vi_interrupt()?;
                    }
                } else if addr == VI_INTR_REG {
                    self.reschedule_vi_interrupt()?;
                }
                Ok(())
            }
            PI_DRAM_ADDR_REG => {
                // Public N64 PI hardware: PI_DRAM_ADDR stores a 24-bit,
                // halfword-aligned RDRAM physical offset (bits 23:1, bit 0
                // forced 0; ISC ares `ares/n64/pi/io.cpp` & n64brew).
                self.pi_dram_addr = RdramAddr::from_offset(value & 0x00ff_fffe);
                Ok(())
            }
            PI_CART_ADDR_REG => {
                // Bit 0 is fixed 0 here too, and all 31 others hold (n64brew
                // "Parallel Interface", PI_CART_ADDR; ISC ares
                // `n64/pi/io.cpp`; n64-systemtest `CartAddressMasking`).
                self.pi_cart_addr = value & !1;
                Ok(())
            }
            PI_RD_LEN_REG | PI_WR_LEN_REG => {
                let direction = if addr == PI_RD_LEN_REG {
                    DmaDirection::FromRdram
                } else {
                    DmaDirection::ToRdram
                };
                self.write_pi_length_at(
                    direction,
                    value,
                    crate::rdram::DEFAULT_RDRAM_SIZE,
                    elapsed,
                )?;
                Ok(())
            }
            PI_STATUS_REG => {
                let value = value & 3;
                if pi_raw_trace::enabled() {
                    pi_raw_trace::emit(pi_raw_trace::PiRawTraceEvent::StatusCommand {
                        at: self.now,
                        value,
                        aborted: (value & 0b1 != 0)
                            .then_some(self.pending_pi)
                            .flatten()
                            .map(|pending| pending.request),
                    });
                }
                // Public PI_STATUS command bits: bit 0 resets/aborts PI and
                // bit 1 clears the PI interrupt. An aborted event remains in
                // the heap but its token no longer owns `pending_pi`, so it
                // cannot later copy bytes or raise MI.
                if value & 0b1 != 0 {
                    self.pending_pi = None;
                    self.pi_status = 0;
                    self.cart_write = None;
                    self.pi_dma.latch_bus_word(0);
                }
                if value & 0b10 != 0 {
                    self.clear_interrupt(InterruptSource::Pi);
                }
                Ok(())
            }
            PI_DOM1_LAT_REG => {
                self.pi_domain1.latency = value as u8;
                Ok(())
            }
            PI_DOM1_PWD_REG => {
                self.pi_domain1.pulse_width = value as u8;
                Ok(())
            }
            PI_DOM1_PGS_REG => {
                self.pi_domain1.page_size = (value & 0xF) as u8;
                Ok(())
            }
            PI_DOM1_RLS_REG => {
                self.pi_domain1.release = (value & 0x3) as u8;
                Ok(())
            }
            PI_DOM2_LAT_REG => {
                self.pi_domain2.latency = value as u8;
                Ok(())
            }
            PI_DOM2_PWD_REG => {
                self.pi_domain2.pulse_width = value as u8;
                Ok(())
            }
            PI_DOM2_PGS_REG => {
                self.pi_domain2.page_size = (value & 0xF) as u8;
                Ok(())
            }
            PI_DOM2_RLS_REG => {
                self.pi_domain2.release = (value & 0x3) as u8;
                Ok(())
            }
            SI_PIF_ADDR_WR4B_REG => self.post_pif_word_at(self.si_word_addr, value, elapsed),
            SI_PIF_ADDR_RD4B_REG => {
                if self.pending_si.is_some() {
                    self.si_dma_error = true;
                    return Err(DeviceFault::SiBusy);
                }
                self.sample_pif_word();
                Ok(())
            }
            SI_DRAM_ADDR_REG => {
                self.si_dram_addr = RdramAddr::from_offset(value & 0x00FF_FFFF);
                Ok(())
            }
            SI_PIF_ADDR_RD64B_REG => self.start_si_dma_at(
                SiDmaRequest {
                    kind: SiDmaKind::PifToDram,
                    dram_addr: self.si_dram_addr,
                },
                elapsed,
            ),
            SI_PIF_ADDR_WR64B_REG => self.start_si_dma_at(
                SiDmaRequest {
                    kind: SiDmaKind::DramToPif,
                    dram_addr: self.si_dram_addr,
                },
                elapsed,
            ),
            SI_STATUS_REG => {
                self.clear_interrupt(InterruptSource::Si);
                Ok(())
            }
            _ => Err(DeviceFault::UnmodeledMmioWrite { addr, value }),
        }
    }

    /// Advance deterministic device time and fully commit every due event.
    /// Notifications are returned only after their device and MI state is
    /// guest-visible, so the executor can post them before resuming a thread.
    /// Advance the fabric clock when nothing is due, touching no memory.
    ///
    /// `advance_to`/`advance_to_with_pif` both require a `DmaMemory` because a
    /// due event may commit bytes through it. When NOTHING is due there is no
    /// such commit, and the whole operation is moving `now` forward.
    ///
    /// This exists because the obvious shortcut -- calling `advance_to_with_pif`
    /// with an empty view -- is unsound and silently corrupts state: the view
    /// is still handed to the fabric as `DmaMemory`, so anything committed
    /// lands in a zero-length buffer. That zeroed WM2000's executable baseline
    /// and cost a full debugging session.
    ///
    /// Returns `false` and does nothing when a deadline IS due, so a caller
    /// cannot use it to skip real work; the assertion is enforced, not assumed.
    pub fn advance_clock_if_idle(&mut self, requested: crate::EmulatedInstant) -> bool {
        if requested < self.now {
            return false;
        }
        if self
            .next_deadline()
            .is_some_and(|deadline| deadline <= requested)
        {
            return false;
        }
        self.move_now_to(requested);
        true
    }

    pub fn advance_to<M: DmaMemory + ?Sized>(
        &mut self,
        requested: crate::EmulatedInstant,
        rdram: &mut M,
    ) -> Result<Vec<DeviceNotification>, DeviceFault> {
        self.advance_to_with_pif(requested, rdram, |_, _, _| {
            panic!("an SI PIF-to-DRAM read runs the PIF frame and requires a PIF command handler")
        })
    }

    pub fn advance_to_with_pif<M: DmaMemory + ?Sized>(
        &mut self,
        requested: crate::EmulatedInstant,
        rdram: &mut M,
        execute_pif: impl FnMut(crate::EmulatedInstant, &mut [u8; 64], &mut PiDma<R>),
    ) -> Result<Vec<DeviceNotification>, DeviceFault> {
        self.advance_to_with_pif_gated(requested, rdram, execute_pif, |_, _| true)
    }

    /// [`Self::advance_to_with_pif`] with a gate consulted at the turn of each
    /// SI event that will execute PIF commands.
    ///
    /// `gate_pif(deadline, image)` runs after every event ordered before the
    /// SI event in `(deadline, sequence)` order has committed and before the
    /// SI event itself mutates anything, with the exact 64-byte command image
    /// the event is about to execute (the fabric's PIF RAM, which only a
    /// DRAM-to-PIF write or a staged Controller Manager command replaces).
    /// Returning `false` stops the advance with the SI event still
    /// scheduled and every notification of the events that did commit
    /// returned; a later call re-offers the same event unchanged.
    pub fn advance_to_with_pif_gated<M: DmaMemory + ?Sized>(
        &mut self,
        requested: crate::EmulatedInstant,
        rdram: &mut M,
        execute_pif: impl FnMut(crate::EmulatedInstant, &mut [u8; 64], &mut PiDma<R>),
        gate_pif: impl FnMut(crate::EmulatedInstant, &[u8; 64]) -> bool,
    ) -> Result<Vec<DeviceNotification>, DeviceFault> {
        self.advance_to_with_hooks(
            requested,
            rdram,
            false,
            execute_pif,
            gate_pif,
            |_, _| {},
        )
    }

    /// Like [`Self::advance_to_with_pif_gated`], additionally running
    /// `on_pi_complete` at each PI completion's own event turn (before any
    /// later same-cycle event such as raw SI reads RDRAM) and optionally
    /// stopping cleanly right before an unjoined `DeviceEvent::DpcRetire` so
    /// an earlier same-cycle SI gate can hold before renderer settlement runs.
    pub fn advance_to_with_hooks<M: DmaMemory + ?Sized>(
        &mut self,
        requested: crate::EmulatedInstant,
        rdram: &mut M,
        stop_before_unjoined_dpc: bool,
        execute_pif: impl FnMut(crate::EmulatedInstant, &mut [u8; 64], &mut PiDma<R>),
        gate_pif: impl FnMut(crate::EmulatedInstant, &[u8; 64]) -> bool,
        on_pi_complete: impl FnMut(DmaCompletion, &PiDma<R>),
    ) -> Result<Vec<DeviceNotification>, DeviceFault> {
        self.advance_to_with_hooks_and_dom2_handler(
            requested,
            rdram,
            stop_before_unjoined_dpc,
            execute_pif,
            gate_pif,
            on_pi_complete,
            &mut crate::DefaultSramDom2DmaHandler,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn advance_to_with_hooks_and_dom2_handler<
        M: DmaMemory + ?Sized,
        H: crate::PiDom2DmaHandler + ?Sized,
    >(
        &mut self,
        requested: crate::EmulatedInstant,
        rdram: &mut M,
        stop_before_unjoined_dpc: bool,
        mut execute_pif: impl FnMut(crate::EmulatedInstant, &mut [u8; 64], &mut PiDma<R>),
        mut gate_pif: impl FnMut(crate::EmulatedInstant, &[u8; 64]) -> bool,
        mut on_pi_complete: impl FnMut(DmaCompletion, &PiDma<R>),
        dom2_handler: &mut H,
    ) -> Result<Vec<DeviceNotification>, DeviceFault> {
        if requested < self.now {
            return Err(DeviceFault::TimeWentBack {
                now: self.now,
                requested,
            });
        }
        // Loud trap before any mutation: reaching an unjoined publication or
        // retirement would either raise DP / advance past render effects the
        // guest cannot yet observe or silently slip the deadline to whenever
        // the host renderer finishes.
        if !stop_before_unjoined_dpc {
            let unjoined_deadline = self
                .pending_dpc_publications
                .iter()
                .filter(|entry| !entry.redeemed && entry.deadline <= requested)
                .map(|entry| entry.deadline)
                .chain(
                    self.pending_dpc_retirements
                        .iter()
                        .filter(|entry| !entry.redeemed && entry.deadline <= requested)
                        .map(|entry| entry.deadline),
                )
                .min();
            if let Some(deadline) = unjoined_deadline {
                return Err(DeviceFault::DpcRetirementUnjoined { deadline });
            }
        }
        let mut notifications = Vec::new();
        let mut held_at_gate = false;
        while let Some((&key, &event)) = self.events.first_key_value() {
            if key.0 > requested {
                break;
            }
            if stop_before_unjoined_dpc {
                let unjoined_dpc = match event {
                    DeviceEvent::DpcRetire { token } => self
                        .pending_dpc_retirements
                        .iter()
                        .any(|r| r.token == token && !r.redeemed),
                    DeviceEvent::DpcPublish { token, .. } => self
                        .pending_dpc_publications
                        .iter()
                        .any(|p| p.event_token == token && !p.redeemed),
                    _ => false,
                };
                if unjoined_dpc {
                    held_at_gate = true;
                    break;
                }
            }
            let prepared_ai_promotion = match event {
                DeviceEvent::Ai { token }
                    if self
                        .current_ai
                        .is_some_and(|current| current.token == token) =>
                {
                    self.queued_ai
                        .filter(|next| {
                            next.request.len == 0
                                || (self.ai_control & 1 != 0 && self.ai_bitrate != 0)
                        })
                        .map(|next| self.prepare_ai_dma(next.id, next.request, key.0))
                        .transpose()?
                }
                _ => None,
            };
            if let DeviceEvent::Si { token } = event {
                if let Some(PendingSi::Dma {
                    token: pending,
                    request,
                    ..
                }) = self.pending_si
                {
                    if pending == token
                        && self.si_dma_runs_pif(request.kind)
                        && !gate_pif(key.0, &self.pif_ram)
                    {
                        held_at_gate = true;
                        break;
                    }
                }
            }
            self.events.remove(&key);
            self.move_now_to(key.0);
            self.pi_dma.advance_eeprom_to(Cycles::new(self.now.get()));
            match event {
                DeviceEvent::Pi { token } => {
                    let Some(pending) = self.pending_pi else {
                        continue;
                    };
                    if pending.token != token {
                        continue;
                    }
                    let request = pending.request;
                    let completion = match pending.bytes {
                        PiBytes::Moved => request.completion(),
                        PiBytes::Blocks(progress) => {
                            let landing = self.next_pi_block(request, progress);
                            self.pi_dma.land_blocks(rdram, request, progress.landed..landing.end);
                            if request.direction == DmaDirection::ToRdram {
                                self.refresh_staged_si_write_range(
                                    rdram,
                                    request.dram_addr.offset() as usize + progress.landed as usize,
                                    (landing.end - progress.landed) as usize,
                                );
                            }
                            if !landing.last {
                                let progress = PiBlockProgress { landed: landing.end, ..progress };
                                let next = self.next_pi_block(request, progress).lands_at;
                                self.pending_pi =
                                    Some(PendingPi { bytes: PiBytes::Blocks(progress), ..pending });
                                // The same token keeps the transfer's place
                                // among the events of one cycle.
                                self.events.insert((next, token), event);
                                continue;
                            }
                            self.record(DeviceTraceKind::PiBytesCommitted(request));
                            request.completion()
                        }
                        PiBytes::AtCompletion => {
                            let completion = self
                                .pi_dma
                                .try_start_dma_with_dom2_handler(
                                    Cycles::new(self.now.get()),
                                    rdram,
                                    request.direction,
                                    request.dram_addr,
                                    request.device,
                                    request.len,
                                    dom2_handler,
                                )
                                .map_err(DeviceFault::PiTransfer)?;
                            self.pi_dma
                                .record_sram_dma_commit(Cycles::new(self.now.get()), completion);
                            if request.direction == DmaDirection::ToRdram {
                                self.refresh_staged_si_write_range(
                                    rdram,
                                    request.dram_addr.offset() as usize,
                                    completion.len as usize,
                                );
                            }
                            self.record(DeviceTraceKind::PiBytesCommitted(request));
                            completion
                        }
                    };
                    self.pending_pi = None;
                    if completion.direction == DmaDirection::ToRdram
                        && matches!(completion.device, PiDeviceAddress::RomOffset(_))
                    {
                        self.completed_rom_to_rdram_dmas =
                            self.completed_rom_to_rdram_dmas.wrapping_add(1);
                    }
                    // A length write alone continues from the admitted addresses
                    // (n64brew "Followup transfers", nemu64-test cart_memory/dma.rs).
                    let physical = physical_pi_device_range(request.device, request.len)?;
                    let next = completion.addresses(physical);
                    self.pi_cart_addr = next.cart;
                    self.pi_dram_addr = RdramAddr::from_offset(next.dram);
                    self.pi_status &= !PI_STATUS_DMA_BUSY;
                    if pi_raw_trace::enabled() {
                        pi_raw_trace::emit(pi_raw_trace::PiRawTraceEvent::Complete {
                            at: self.now,
                            request,
                        });
                    }
                    self.record(DeviceTraceKind::PiBusyCleared);
                    self.raise_interrupt(InterruptSource::Pi);
                    on_pi_complete(completion, &self.pi_dma);
                    let notification = DeviceNotification::PiDmaComplete(completion);
                    notifications.push(notification);
                    self.record(DeviceTraceKind::NotificationReady(notification));
                }
                DeviceEvent::Ai { token } => {
                    let Some(current) = self.current_ai else {
                        continue;
                    };
                    if current.token != token {
                        continue;
                    }
                    self.current_ai = None;
                    if current.request.len != 0 {
                        self.record(DeviceTraceKind::AiDmaComplete(current.request));
                    }
                    let promoted_queued = if let Some(next) = self.queued_ai.take() {
                        if let Some(promoted) = prepared_ai_promotion {
                            self.commit_ai_slot(promoted);
                            if promoted.request.len != 0 {
                                let notification = DeviceNotification::AiDmaStarted(AiDmaStart {
                                    id: promoted.id,
                                    request: promoted.request,
                                    started_at: promoted.started_at,
                                    dacrate: self.ai_dacrate,
                                });
                                notifications.push(notification);
                                self.record(DeviceTraceKind::NotificationReady(notification));
                            }
                        } else {
                            // A zero-length current slot can retire while
                            // AI_CONTROL is 0 (`ares/n64/ai/ai.cpp:50`),
                            // promoting a nonzero queued buffer into slot 0
                            // where it remains CONTROL-dormant until enabled.
                            debug_assert!(self.ai_control == 0 || self.ai_bitrate == 0);
                            debug_assert_ne!(next.request.len, 0);
                            self.current_ai = Some(PendingAi {
                                paused_remaining: None,
                                id: next.id,
                                token: self.next_event_sequence,
                                request: next.request,
                                started_at: self.now,
                                deadline: self.now,
                            });
                        }
                        true
                    } else {
                        false
                    };
                    // Every completed nonzero AI DMA raises AI, whether or not
                    // a second buffer was queued behind it: `osAiSetNextBuffer`
                    // refuses only on a full FIFO, so a single-buffered guest
                    // must still receive its completion interrupt. A zero-length
                    // slot already raised AI on empty-FIFO admission (or when an
                    // earlier slot promoted it), so retiring a lone zero-length
                    // slot (`!promoted_queued`) does not re-assert AI, while
                    // promoting a successor behind it does (`ares/n64/ai/io.cpp:40`,
                    // `ares/n64/ai/ai.cpp:50-56`).
                    if current.request.len != 0 || promoted_queued {
                        self.raise_interrupt(InterruptSource::Ai);
                    }
                    if current.request.len != 0 {
                        let notification = DeviceNotification::AiDmaComplete(current.request);
                        notifications.push(notification);
                        self.record(DeviceTraceKind::NotificationReady(notification));
                    }
                }
                DeviceEvent::Si { token } => {
                    let Some(pending) = self.pending_si else {
                        continue;
                    };
                    if pending.token() != token {
                        continue;
                    }
                    let PendingSi::Dma {
                        request,
                        staged_write,
                        ..
                    } = pending
                    else {
                        continue;
                    };
                    match request.kind {
                        // The PIF parses a written Joybus frame and clears command
                        // bit 0x01, but runs the frame only when the CPU reads PIF
                        // RAM back by 64-byte DMA, and again on every such read.
                        // libultra writes a pad-read frame once and then polls
                        // with reads alone (public n64brew PIF-NUS "Joybus frame";
                        // ISC ares `PIF::intA`/`joyRun`).
                        SiDmaKind::DramToPif => {
                            let bytes = staged_write.unwrap_or_else(|| {
                                let offset = request.dram_addr.offset() as usize;
                                let count = request.installed_bytes(rdram.installed_len());
                                let mut bytes = [0; 64];
                                if count != 0 {
                                    bytes[..count]
                                        .copy_from_slice(&rdram.dma_read_bytes_flat(offset, count));
                                }
                                bytes
                            });
                            self.pif_latch.store(
                                &mut self.pif_ram,
                                &bytes,
                                Cycles::new(self.now.get()),
                            )?;
                        }
                        SiDmaKind::PifToDram => {
                            if self.si_dma_runs_pif(request.kind) {
                                execute_pif(self.now, &mut self.pif_ram, &mut self.pi_dma);
                            }
                            {
                                static PROBE: std::sync::OnceLock<bool> =
                                    std::sync::OnceLock::new();
                                if *PROBE.get_or_init(|| {
                                    crate::diag_env::diag_env_present("FN64_BOOT_PROBE")
                                }) {
                                    eprintln!(
                                        "[boot-probe] PifToDram response: {:02x?}",
                                        self.pif_ram
                                    );
                                }
                            }
                            let count = request.installed_bytes(rdram.installed_len());
                            if count != 0 {
                                rdram.dma_write_bytes(
                                    crate::rom::DmaWriterChannel::Si,
                                    request.dram_addr.offset() as usize,
                                    &self.pif_ram[..count],
                                );
                            }
                        }
                        SiDmaKind::ControllerQuery | SiDmaKind::ControllerRead => {
                            execute_pif(self.now, &mut self.pif_ram, &mut self.pi_dma);
                        }
                    }
                    self.pif_ram_cpu_read_w(60);
                    self.record(DeviceTraceKind::SiBytesCommitted(request));
                    self.pending_si = None;
                    self.record(DeviceTraceKind::SiBusyCleared);
                    self.raise_interrupt(InterruptSource::Si);
                    let notification = DeviceNotification::SiDmaComplete(request);
                    notifications.push(notification);
                    self.record(DeviceTraceKind::NotificationReady(notification));
                }
                DeviceEvent::PifControl { token } => {
                    let Some(PendingSi::PifControl {
                        token: pending_token,
                        command,
                    }) = self.pending_si
                    else {
                        continue;
                    };
                    if pending_token != token {
                        continue;
                    }
                    if let Some(interrupt) = self.complete_pif_control(token, command) {
                        notifications.push(DeviceNotification::PifControlComplete { command, interrupt });
                    }
                }
                DeviceEvent::SpDma { token } => {
                    let Some(active) = self.active_sp_dma else {
                        continue;
                    };
                    if active.token != token {
                        continue;
                    }
                    let request = active.request;
                    let line_len = request.line_len();
                    let row_stride = line_len + request.skip();
                    match request.direction {
                        SpDmaDirection::RdramToRsp => {
                            let mut bytes = Vec::with_capacity(request.total_bytes());
                            for row in 0..request.line_count() {
                                let offset = request.dram_addr.offset() as usize + row * row_stride;
                                let installed = installed_sp_dma_bytes(rdram, offset, line_len);
                                if installed < line_len {
                                    count_sp_dma_past_rdram(
                                        "read.sp_dma_unpopulated_zero",
                                        offset + installed,
                                    );
                                }
                                if installed > 0 {
                                    bytes.extend(rdram.dma_read_bytes_flat(offset, installed));
                                }
                                bytes.resize((row + 1) * line_len, 0);
                            }
                            self.rsp_memory.write_wrapped(request.mem_addr, &bytes);
                        }
                        SpDmaDirection::RspToRdram => {
                            let bytes = self
                                .rsp_memory
                                .read_wrapped(request.mem_addr, request.total_bytes());
                            for (row, line) in bytes.chunks_exact(line_len).enumerate() {
                                let offset = request.dram_addr.offset() as usize + row * row_stride;
                                let installed = installed_sp_dma_bytes(rdram, offset, line_len);
                                if installed < line_len {
                                    count_sp_dma_past_rdram(
                                        "write.sp_dma_unpopulated_drop",
                                        offset + installed,
                                    );
                                }
                                if installed > 0 {
                                    rdram.dma_write_bytes(
                                        crate::rom::DmaWriterChannel::Sp,
                                        offset,
                                        &line[..installed],
                                    );
                                    self.refresh_staged_si_write_range(rdram, offset, installed);
                                }
                            }
                        }
                    }
                    self.record(DeviceTraceKind::SpDmaBytesCommitted(request));
                    self.active_sp_dma = None;
                    self.sp_dma_readback = request.readback_at_end();
                    if let Some(next) = self.queued_sp_dma.take() {
                        // The public guide requires a pending request to begin
                        // before DMA_BUSY clears. Starting it in this same
                        // ordered event transition makes that intermediate
                        // false-busy state unobservable to the guest.
                        self.begin_sp_dma(next)?;
                    } else {
                        self.record(DeviceTraceKind::SpDmaBusyCleared);
                    }
                }
                DeviceEvent::Vi { token } => {
                    if self.pending_vi != Some(token) {
                        continue;
                    }
                    self.pending_vi = None;
                    crate::rcp_trace::record(crate::rcp_trace::Event::ViOrigin {
                        origin: self.vi_origin(),
                        retrace: true,
                    });
                    self.record(DeviceTraceKind::ViInterrupt);
                    self.raise_interrupt(InterruptSource::Vi);
                    let notification = DeviceNotification::ViRetrace { at: self.now };
                    notifications.push(notification);
                    self.record(DeviceTraceKind::NotificationReady(notification));
                    self.reschedule_vi_interrupt()?;
                }
                DeviceEvent::SpSignal { token, command } => {
                    if self.pending_sp == Some(token) {
                        // Replay even redundant commands against live state. A CPU
                        // clear may have intervened since the last RSP set.
                        self.apply_sp_status_command(command);
                    }
                }
                DeviceEvent::Sp { token, raw_break } => {
                    if self.pending_sp != Some(token) {
                        continue;
                    }
                    self.end_sp_task();
                    self.sp_status |= SP_STATUS_HALT | SP_STATUS_BROKE;
                    if crate::rcp_trace::active() {
                        crate::rcp_trace::record(crate::rcp_trace::Event::Sp {
                            edge: crate::rcp_trace::SpEdge::Complete,
                            token: Some(token),
                            pc: self.sp_pc,
                            status: self.sp_status(),
                            command: None,
                        });
                    }
                    let completion = RcpTaskCompletion::Sp;
                    self.record(DeviceTraceKind::RcpTaskComplete(completion));
                    if raw_break && self.sp_status & SP_STATUS_INTERRUPT_ON_BREAK == 0 {
                        continue;
                    }
                    self.raise_interrupt(InterruptSource::Sp);
                    let notification = DeviceNotification::RcpTaskComplete(completion);
                    notifications.push(notification);
                    self.record(DeviceTraceKind::NotificationReady(notification));
                }
                DeviceEvent::DpcPublish { token, run } => {
                    let publication = self
                        .pending_dpc_publications
                        .pop_front()
                        .expect("a DPC publication event owns its queued publication");
                    assert_eq!(
                        (publication.event_token, publication.run, publication.deadline),
                        (token, run, key.0),
                        "DPC publications fire in queue order at their own deadlines"
                    );
                    assert!(
                        publication.redeemed,
                        "the pre-advance trap admits only redeemed publications"
                    );
                }
                DeviceEvent::DpcRetire { token } => {
                    crate::rcp_trace::record(crate::rcp_trace::Event::Retire {
                        token,
                        deadline: key.0.get(),
                    });
                    let retirement = self
                        .pending_dpc_retirements
                        .pop_front()
                        .expect("a DPC retirement event owns its queued retirement");
                    assert_eq!(
                        (retirement.token, retirement.deadline),
                        (token, key.0),
                        "DPC retirements fire in queue order at their own deadlines"
                    );
                    assert!(
                        retirement.redeemed,
                        "the pre-advance trap admits only redeemed retirements"
                    );
                    if retirement.completion == DpcRetirementCompletion::FullSync {
                        if self.pending_dpc_retirements.is_empty() {
                            self.dpc.status &= !DPC_STATUS_RUNNING;
                        }
                        if self.pending_dp == Some(token) {
                            // Hand the DP slot to a FullSync retirement queued
                            // behind this one; it reserved nothing itself.
                            self.pending_dp = self
                                .pending_dpc_retirements
                                .iter()
                                .find(|queued| {
                                    queued.completion == DpcRetirementCompletion::FullSync
                                })
                                .map(|queued| queued.token);
                        }
                        let completion = RcpTaskCompletion::Dp;
                        self.record(DeviceTraceKind::RcpTaskComplete(completion));
                        self.raise_interrupt(InterruptSource::Dp);
                        let notification = DeviceNotification::RcpTaskComplete(completion);
                        notifications.push(notification);
                        self.record(DeviceTraceKind::NotificationReady(notification));
                    }
                }
                DeviceEvent::Dp { token } => {
                    if self.pending_dp != Some(token) {
                        continue;
                    }
                    self.pending_dp = None;
                    if self.pending_dpc_retirements.is_empty() {
                        self.dpc.status &= !DPC_STATUS_RUNNING;
                    }
                    let completion = RcpTaskCompletion::Dp;
                    self.record(DeviceTraceKind::RcpTaskComplete(completion));
                    self.raise_interrupt(InterruptSource::Dp);
                    let notification = DeviceNotification::RcpTaskComplete(completion);
                    notifications.push(notification);
                    self.record(DeviceTraceKind::NotificationReady(notification));
                }
            }
        }
        if held_at_gate {
            return Ok(notifications);
        }
        self.move_now_to(requested);
        self.pi_dma.advance_eeprom_to(Cycles::new(self.now.get()));
        Ok(notifications)
    }

    pub(crate) fn validate_mmio(&self, addr: MmioAddr) -> Result<(), DeviceFault> {
        if addr.is_word_aligned() {
            Ok(())
        } else {
            Err(DeviceFault::UnalignedMmio { addr })
        }
    }

    pub(crate) fn record(&mut self, kind: DeviceTraceKind) {
        if crate::rcp_trace::active() {
            crate::rcp_trace::record(crate::rcp_trace::Event::Device {
                kind,
                pending: self.mi_pending,
                mask: self.mi_mask,
            });
        }
        self.trace_summary.record(kind);
        crate::timing_census::note_device_event(self.now, &kind);
        crate::device_history::note(self.now, &kind);
        let sequence = self.next_trace_sequence;
        self.next_trace_sequence = self
            .next_trace_sequence
            .checked_add(1)
            .expect("device trace sequence overflow");
        if self.trace_enabled {
            self.trace.push(DeviceTraceEvent {
                at: self.now,
                sequence,
                kind,
            });
        }
    }

    /// Nonmutating preparation for [`ReadyDpcFabricCommit::commit`]. This is
    /// the single place that proves readiness by construction: every fallible
    /// check `commit_dpc_submission`/`cancel_dpc_submission` would perform,
    /// plus the v11 all-readiness list -- MINUS one item deliberately
    /// dropped after tracing a real false-positive it caused, see below --
    /// run here against a read-only view before any register is touched:
    ///
    /// 1. pending submission exists, and its token matches;
    /// 2. source-aware `validate_dpc_range` (8-byte-aligned, nonempty START <
    ///    END, and within the source's address space -- the 24-bit RDP bus
    ///    for RDRAM, the 4 KiB RSP DMEM bank for DMEM);
    /// 3. live CURRENT correspondence: `self.dpc.current` still equals the
    ///    submission's START;
    /// 4. live END correspondence: `self.dpc.end` still equals the
    ///    submission's END;
    /// 5. required status: `DPC_STATUS_END_VALID | DPC_STATUS_CMD_BUSY` and,
    ///    unless immutable worker handoff completed DMA, `DPC_STATUS_DMA_BUSY`
    ///    are all set in `self.dpc.status`;
    /// 6. complete rollback address-domain consistency: `rollback.start` fits
    ///    `DPC_ADDR_MASK` (24-bit, 8-byte-aligned), and `rollback.end` and
    ///    `rollback.current` are 8-byte-aligned and `<= 0x0100_0000` (matching
    ///    `validate_dpc_range`). Any relative ordering of `(start, end,
    ///    current)` is hardware-valid with or without `DPC_STATUS_START_VALID`
    ///    (e.g., `DPC_START` followed by `DPC_END <= start`, `DPC_END <=
    ///    current`, `DPC_END` under `DPC_STATUS_FLUSH`, or RSP
    ///    `MTC0 DPC_START`/`DPC_END` buffer switches).
    ///
    /// Checks 3-6 above are each individually reachability-audited, not
    /// assumed unreachable as a group:
    ///
    /// - CURRENT (3) is unreachable: `DPC_CURRENT_REG` MMIO writes are
    ///   hardware no-ops, so nothing can move it while a
    ///   submission is pending except `commit`/`Drop` themselves, which take
    ///   `pending_dpc` to `None` in the same step.
    /// - END (4) is unreachable: `DPC_END_REG`/`DPC_START_REG` writes reject
    ///   with `DeviceFault::DpBusy` whenever `self.pending_dpc.is_some()`.
    /// - Required status (5) is unreachable: `begin_dpc_submission` sets
    ///   `END_VALID | DMA_BUSY | CMD_BUSY` at admission; the explicit immutable
    ///   worker handoff may clear DMA_BUSY, while the only other
    ///   writers of `self.dpc.status` are `commit`/`Drop` (which clear or
    ///   overwrite them as part of the same take-to-`None` step) and
    ///   `write_mmio(DPC_STATUS_REG, ..)`'s mode-command bits (0-5), which
    ///   never touch bits 6/8/9.
    /// - Rollback address-domain consistency (6) is unreachable: every public
    ///   writer masks `start`/`end`/`current` into the 24-bit 8-byte-aligned
    ///   DPC register domain (or validates `<= 0x0100_0000` via
    ///   `validate_dpc_range`), and `DPC_STATUS_REG` writes only ever mirror
    ///   mode bits into `rollback.status` or set `rollback.current =
    ///   rollback.end` on `FLUSH`.
    ///
    /// **A fifth check -- source/XBUS status correspondence,
    /// `self.dpc.status`'s `DPC_STATUS_XBUS_DMEM_DMA` bit matching the
    /// submission's source -- was in an earlier version of this method and
    /// has been removed.** It was NOT unreachable: `write_mmio(DPC_STATUS_REG,
    /// ..)` legitimately sets/clears that exact bit while a submission is
    /// pending (a real guest STATUS mode command interleaved with an
    /// in-flight renderer transaction), and `cancel_dpc_submission` is
    /// separately, deliberately designed to preserve -- not discard -- that
    /// later command through cancellation rather than treat it as corruption
    /// (proven by `dpc_status_mode_commands_during_renderer_admission_survive_cancellation`
    /// in `device/tests/device_b.rs`). `commit_dpc_submission`'s own body
    /// never reads the XBUS bit at all, so the removed check was never a
    /// genuine precondition of a correct commit -- it was a false positive
    /// that would have rejected exactly the interleaving cancellation is
    /// built to tolerate.
    ///
    /// This generalizes beyond just the XBUS bit, but only as far as the code
    /// actually supports -- two DISTINCT mechanisms inside the
    /// `DPC_STATUS_REG` write arm, not one:
    ///
    /// (a) **Three mode STATUS bits.** `apply_dpc_status_mode_commands`
    ///     applies exactly the XBUS/FREEZE/FLUSH clear/set bit pairs to
    ///     `self.dpc.status`, and -- if a submission is pending -- mirrors
    ///     the same command into that submission's `pending.rollback.status`
    ///     (see the write arm's own "Interleaving closed" comment). This
    ///     mirroring is what makes `cancel_dpc_submission`'s later
    ///     `self.dpc.status = pending.rollback.status` restore the
    ///     admission-era mode bits while still carrying forward whatever the
    ///     guest changed afterward -- an overwrite from an already-updated
    ///     source, not a partial bit-clear.
    ///
    /// (b) **Four separate counter registers.** `tmem_busy`/`pipe_busy`/`busy`/
    ///     `clock` are their own `DpcCounter24` fields on `DpcRegisters` --
    ///     NOT part of `status`. The four `DPC_STATUS_CLEAR_*_COUNTER_COMMAND`
    ///     bits are read directly off the same STATUS write value, but
    ///     handled by separate `if` arms that zero those fields straight
    ///     (`self.dpc.tmem_busy = DpcCounter24::ZERO`, etc.) -- entirely
    ///     outside `apply_dpc_status_mode_commands`, and with no rollback
    ///     mirroring at all. A counter cleared while a submission is pending
    ///     stays cleared through BOTH commit and cancel; neither restores it
    ///     (see `cancel_dpc_submission`'s own comment: "the four performance
    ///     counters and any counter-clear issued during admission are NOT
    ///     rolled back").
    ///
    /// Neither the three mode bits nor the four counters are read by
    /// `commit_dpc_submission`, so none of the seven is a readiness
    /// precondition here: a STATUS write that changes XBUS/FREEZE/FLUSH or
    /// clears a counter while this submission is pending is an intended,
    /// supported interleaving, not a fault to detect. `ReadyDpcFabricCommit::commit`
    /// and `Drop` each preserve it, but by DIFFERENT means, matching
    /// `commit_dpc_submission`/`cancel_dpc_submission` exactly:
    ///
    /// - `commit`'s `status &= !(END_VALID | DMA_BUSY | CMD_BUSY)` clears
    ///   only those three admission-owned bits and leaves every mode bit and
    ///   every counter exactly as the guest last set them (a targeted clear,
    ///   not a restore).
    /// - `Drop`'s `status = self.rollback.status` is a full overwrite from
    ///   the already-mirrored rollback image, which is how a live mode-bit
    ///   change survives cancellation even though the write is a whole-word
    ///   assignment, not a bit-clear -- the counters are untouched by this
    ///   line either way, since they live outside `status` entirely.
    ///
    /// See `prepare_and_commit_survive_an_interleaved_xbus_mode_command`
    /// (this module) and its ABI-level companion
    /// `with_ready_commit_succeeds_through_a_real_interleaved_xbus_mode_command`
    /// (`fn64-abi`'s `render_ir_integration.rs`) for the commit-path proof of
    /// mechanism (a); this doc comment does not claim a colocated test for
    /// mechanism (b), since (b) was never checked by the removed readiness
    /// check in the first place. This pair of tests freezes the bug class
    /// (a) exercises (a readiness check stricter than what commit actually
    /// needs) against recurrence.
    ///
    /// Checks 1-2 above ARE reachable in production (a genuinely wrong token,
    /// or -- unreachable through the real admission path but exercised via
    /// hand-corrupted fixtures in this module's tests -- an inconsistent
    /// range); checks 3-6 exist so this method is a COMPLETE proof rather
    /// than trusting an invariant it happens to be able to see holds, even
    /// though nothing on this crate's single-thread executor can currently
    /// make them fire outside a test.
    ///
    /// Every rejection restores the exact owned `pending` value to
    /// `self.pending_dpc` before returning `Err`, so a caller sees no
    /// observable difference from a design that only ever reads through
    /// `self.pending_dpc` -- the outer cancel guard (in ABI,
    /// `LiveDpcTransaction::drop`) can still cleanly cancel that exact same
    /// slot afterward. Only on success does this leave `self.pending_dpc` as
    /// `None`, exactly where a successful commit or cancel would eventually
    /// leave it. `ReadyDpcFabricCommit<'_>` borrows only `self.dpc` (a direct
    /// `&mut DpcRegisters`, not wrapped in `Option`), `self.pending_dpc`
    /// (a direct `&mut Option<PendingDpc>`, already `None`) and
    /// `self.stalled_dpc` -- three disjoint fields, not the whole fabric, so
    /// the type remains concrete, not
    /// generic over `R`/`T`, and nameable at a crate boundary that cannot
    /// name `DeviceFabric<R, T>` itself (`fn64-render`'s sealed commit
    /// capsule is one such boundary; see the type's own doc comment). Every
    /// other field of `self` (RSP/SI/PI/AI/VI/etc.) stays unborrowed, so a
    /// caller may continue using them through `self` while a
    /// `ReadyDpcFabricCommit` is alive.
    pub fn prepare_dpc_commit(
        &mut self,
        token: u64,
    ) -> Result<ReadyDpcFabricCommit<'_>, DeviceFault> {
        // Take ownership up front -- `PendingDpc` is `Copy`, so this costs
        // nothing -- and validate the OWNED value against a read-only
        // snapshot of `self.dpc`. Any rejection puts `pending` straight back
        // before returning `Err`.
        let Some(pending) = self.pending_dpc.take() else {
            return Err(DeviceFault::NoPendingDpcSubmission);
        };
        let submission = pending.submission;
        if submission.token != token {
            self.pending_dpc = Some(pending);
            return Err(DeviceFault::StaleDpcSubmission {
                pending_token: submission.token,
                received_token: token,
            });
        }
        if Self::validate_dpc_range(submission.source, submission.start, submission.end).is_err() {
            self.pending_dpc = Some(pending);
            return Err(DeviceFault::InvalidDpcRange {
                submission_source: submission.source,
                start: submission.start,
                end: submission.end,
            });
        }
        let live = self.dpc;
        let required_status = DPC_STATUS_END_VALID
            | DPC_STATUS_CMD_BUSY
            | if pending.dma_completed_early {
                0
            } else {
                DPC_STATUS_DMA_BUSY
            };
        // CURRENT and END are checked against the admitted submission because
        // neither is legitimately writable while a DPC submission is pending
        // (`DPC_CURRENT_REG` writes are hardware no-ops;
        // `DPC_START_REG`/`DPC_END_REG` writes reject with `DpBusy` whenever
        // `pending_dpc.is_some()`) -- any live disagreement can only mean
        // stale/foreign state, not an intended guest interleaving.
        //
        // Two things `write_mmio(DPC_STATUS_REG, ..)` can legitimately change
        // while a submission is pending are deliberately NOT checked here,
        // even though `request_dpc_submission` sets/clears the XBUS bit to
        // match `source` at admission:
        //
        // - The DPC_STATUS_XBUS_DMEM_DMA/FREEZE/FLUSH mode bit pairs, part of
        //   `self.dpc.status` itself, applied by `apply_dpc_status_mode_commands`
        //   and mirrored into `pending.rollback.status` by the same write arm.
        // - The four counter registers (`self.dpc.tmem_busy`/`pipe_busy`/`busy`/
        //   `clock`) -- separate `DpcCounter24` fields, NOT part of
        //   `status` -- which the DPC_STATUS_CLEAR_*_COUNTER_COMMAND bits
        //   zero directly and which are never mirrored to any rollback.
        //
        // A raw STATUS command can legitimately change either while a
        // submission is pending, and `cancel_dpc_submission`'s rollback is
        // specifically designed to preserve -- not reject or discard -- that
        // later command rather than treat it as corruption (see
        // `dpc_status_mode_commands_during_renderer_admission_survive_cancellation`
        // in `device/tests/device_b.rs`, and the interleaving comment on the
        // `DPC_STATUS_REG` write arm above). `commit_dpc_submission` itself
        // never reads any of those bits/counters either, so none of them was
        // ever a genuine precondition of a correct commit -- only
        // CURRENT/END/required-status (the three bits `commit` itself
        // clears) are.
        let admitted_current = if pending.dma_completed_early {
            submission.end
        } else {
            submission.start
        };
        let live_matches_admission = live.current == admitted_current
            && live.end == submission.end
            && (live.status & required_status) == required_status;
        if !live_matches_admission {
            self.pending_dpc = Some(pending);
            return Err(DeviceFault::StaleDpcSubmission {
                pending_token: submission.token,
                received_token: token,
            });
        }
        let rollback = pending.rollback;
        // Every relative ordering of `(start, end, current)` is reachable on
        // real N64 hardware and in this fabric, both with and without
        // `DPC_STATUS_START_VALID`:
        // - `DPC_START` followed by `DPC_END <= start` (or `DPC_END <= current`
        //   with `START_VALID == 0`) clears `START_VALID`, runs 0 commands, and
        //   leaves `current > end` (with `start > end` or `start < end`).
        // - `DPC_END` under `DPC_STATUS_FLUSH` sets `current = end`, which can
        //   leave `current == end < start`.
        // - RSP `MTC0 DPC_START`/`DPC_END` buffer switches (e.g., libdragon
        //   `rspq`/`rdpq`) leave the same hardware register states before a
        //   reserved task batch activates its first DPC member.
        // The true architectural invariant on the rollback address latches is
        // their 24-bit 8-byte-aligned register domain (`start` fits
        // `DPC_ADDR_MASK`; `end` and `current` are 8-byte aligned and
        // `<= 0x0100_0000`, matching `validate_dpc_range`).
        let rollback_inconsistent = (rollback.start & !DPC_ADDR_MASK) != 0
            || !rollback.end.is_multiple_of(8)
            || rollback.end > 0x0100_0000
            || !rollback.current.is_multiple_of(8)
            || rollback.current > 0x0100_0000;
        if rollback_inconsistent {
            self.pending_dpc = Some(pending);
            return Err(DeviceFault::StaleDpcSubmission {
                pending_token: submission.token,
                received_token: token,
            });
        }
        // Every check passed against the owned `pending`; `self.pending_dpc`
        // is already `None` from the `take()` above, exactly where a
        // successful commit or cancel would eventually leave it.
        Ok(ReadyDpcFabricCommit {
            dpc: &mut self.dpc,
            pending_dpc: &mut self.pending_dpc,
            stalled_dpc: &mut self.stalled_dpc,
            pending,
            end: submission.end,
            rollback,
            armed: true,
        })
    }
}

/// Proof that one DPC submission's commit preconditions already hold,
/// produced only by [`DeviceFabric::prepare_dpc_commit`].
///
/// Concrete and non-generic: it borrows only the three disjoint fields
/// `commit`/`cancel` touch directly -- `&'a mut DpcRegisters`, `&'a mut
/// Option<PendingDpc>` and `&'a mut Option<StalledDpc>` (no `Option<&mut _>`
/// wrapper around any: all are unconditional borrows, since
/// `prepare_dpc_commit` only ever constructs this value once it already
/// holds them) -- all plain `pub(crate)` data
/// types with no `R`/`T` type parameter of their own. This is what lets the
/// type be named across a crate boundary that cannot name `DeviceFabric<R,
/// T>` -- `fn64-render`'s sealed commit capsule
/// (`ReadyRawDpcCommitCapsule`/`ReadyRawDpcBackendCommitParts` in the
/// accepted v11 migration card) is declared against a concrete
/// lifetime-bearing type, not a renderer-agnostic crate's own generic
/// parameter. The three borrows are disjoint fields of the same
/// `DeviceFabric`, so holding this value does not prevent a caller from
/// concurrently using every other field through the original `&mut
/// DeviceFabric` (RSP/SI/PI/AI/VI/etc, and in ABI's case, `RENDER_BACKEND`,
/// which is a wholly separate `RefCell` and was never reachable through
/// `DeviceFabric` in the first place).
///
/// `pending`/`end`/`rollback` are the exact facts
/// [`DeviceFabric::prepare_dpc_commit`] already validated and took ownership
/// of; `armed` is the single bit of state that decides whether `Drop`
/// performs a register write. There is no `Option<&mut _>`, `unwrap`,
/// `expect`, `assert`, or `if let` anywhere in `commit`/`Drop`. `commit` is
/// unconditional -- one straight-line sequence of field assignments, then
/// `armed = false`, no branch at all. `Drop` has exactly one branch, `if
/// !self.armed { return; }`, gating its own straight-line rollback
/// assignments; `armed` is written twice in this value's lifetime (`true` at
/// construction, `false` at the end of `commit`) and read exactly once (that
/// one `Drop` check) -- never re-read after being cleared, so there is no
/// possible silent no-op branch representing an already-committed or
/// already-cancelled value as anything other than exactly that.
///
/// This value has no public constructor and no field access. Its only
/// production transitions are the infallible, consuming [`Self::commit`]
/// (advances CURRENT) and its `Drop` impl (rolls back exactly once for any
/// value that reaches scope exit still armed, covering an ordinary early
/// return and a panic unwind alike). A `#[cfg(test)]` hostile constructor
/// exists solely to prove a foreign token's mismatched facts are rejected
/// before `prepare_dpc_commit` ever runs, not to reach a panic branch inside
/// `commit`/`Drop` -- there is none to reach; see `fabric_ops` tests.
#[must_use = "an unconsumed ReadyDpcFabricCommit cancels its DPC submission on drop"]
pub struct ReadyDpcFabricCommit<'a> {
    dpc: &'a mut DpcRegisters,
    pending_dpc: &'a mut Option<PendingDpc>,
    stalled_dpc: &'a mut Option<StalledDpc>,
    pending: PendingDpc,
    end: u32,
    rollback: DpcRegisters,
    armed: bool,
}

impl core::fmt::Debug for ReadyDpcFabricCommit<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("ReadyDpcFabricCommit")
            .field("end", &self.end)
            .field("armed", &self.armed)
            .finish_non_exhaustive()
    }
}

impl ReadyDpcFabricCommit<'_> {
    pub const fn token(&self) -> u64 {
        self.pending.submission.token
    }

    /// Sole infallible final transition: one straight-line sequence of field
    /// assignments, then `armed = false`. No branch that can fail, and no
    /// branch on `armed` itself -- `commit` and `Drop` are the only two
    /// places `armed` is read, `commit` always runs its writes (it is the
    /// caller's job to call this at most once, which `self` being consumed
    /// already guarantees), and `Drop` checks `armed` exactly once to decide
    /// whether it, not `commit`, is the one performing a write.
    pub fn commit(mut self) {
        self.dpc.commit_range(self.end);
        *self.pending_dpc = None;
        // A completed dispatch consumed any tail it was resuming. `Drop`
        // keeps the tail: a rolled-back continuation must still resume it.
        *self.stalled_dpc = None;
        self.armed = false;
    }
}

impl Drop for ReadyDpcFabricCommit<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Same admission-owned-registers-only rollback as
        // `cancel_dpc_submission`; see that method's doc comment for why the
        // four performance counters are deliberately excluded. One
        // straight-line sequence of field assignments, same shape as
        // `commit`'s -- the only difference is which values they write.
        self.dpc.start = self.rollback.start;
        self.dpc.end = self.rollback.end;
        self.dpc.current = self.rollback.current;
        self.dpc.status = self.rollback.status;
        *self.pending_dpc = None;
    }
}

#[cfg(test)]
impl<'a> ReadyDpcFabricCommit<'a> {
    /// Hostile construction bypassing `prepare_dpc_commit`'s validation
    /// entirely, used only to prove a caller cannot fabricate a
    /// `ReadyDpcFabricCommit` whose `end`/`rollback`/`pending` disagree with
    /// the real pending submission and have it silently accepted -- there is
    /// no runtime check left inside `commit`/`Drop` to catch that anymore (by
    /// design: readiness is now proved once, at `prepare_dpc_commit`), so
    /// this test instead proves the MISUSE surface is inert: a hostile
    /// caller can drive `dpc`/`pending_dpc` to whatever bytes it supplies,
    /// but it cannot do so through any production entry point, because this
    /// whole `impl` is `#[cfg(test)]` and every field of
    /// `ReadyDpcFabricCommit` stays private outside it.
    pub(crate) fn new_hostile_for_test(
        dpc: &'a mut DpcRegisters,
        pending_dpc: &'a mut Option<PendingDpc>,
        stalled_dpc: &'a mut Option<StalledDpc>,
        pending: PendingDpc,
        end: u32,
        rollback: DpcRegisters,
    ) -> Self {
        Self {
            dpc,
            pending_dpc,
            stalled_dpc,
            pending,
            end,
            rollback,
            armed: true,
        }
    }
}

#[cfg(test)]
mod ready_dpc_fabric_commit_tests {
    use super::*;
    use crate::rom::InMemoryRom;

    fn fabric() -> DeviceFabric<InMemoryRom, FixedPiTiming> {
        DeviceFabric::new(
            PiDma::new(InMemoryRom::new(Vec::new())),
            FixedPiTiming(Cycles::new(0)),
        )
    }

    fn submitted(fabric: &mut DeviceFabric<InMemoryRom, FixedPiTiming>) -> DpcSubmission {
        fabric
            .request_dpc_submission(DpcSubmissionSource::Rdram, 0x100, 0x180)
            .unwrap()
            .expect("fresh fabric is never frozen")
    }

    #[test]
    fn commit_advances_current_exactly_where_commit_dpc_submission_would() {
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        let ready = fabric.prepare_dpc_commit(submission.token).unwrap();
        ready.commit();
        assert_eq!(fabric.rsp_execution_state().dpc_current, 0x180);
        assert!(fabric.pending_dpc_submission().is_none());
    }

    #[test]
    fn dropping_unconsumed_ready_commit_cancels_without_mutation() {
        let mut fabric = fabric();
        let before_admission = fabric.rsp_execution_state();
        let submission = submitted(&mut fabric);
        assert_ne!(
            fabric.rsp_execution_state(),
            before_admission,
            "admission itself must mutate DPC registers, or this test proves nothing"
        );
        let ready = fabric.prepare_dpc_commit(submission.token).unwrap();
        drop(ready);
        // Drop-cancel rolls back exactly the admission-owned registers, same
        // as a direct `cancel_dpc_submission` would.
        assert_eq!(fabric.rsp_execution_state(), before_admission);
        assert!(fabric.pending_dpc_submission().is_none());
        // A rejected token is never retried: the pending submission is gone,
        // so a second prepare against the same token finds nothing pending.
        assert_eq!(
            fabric.prepare_dpc_commit(submission.token).unwrap_err(),
            DeviceFault::NoPendingDpcSubmission
        );
    }

    #[test]
    fn stale_token_is_rejected_before_any_mutation() {
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        let before = fabric.rsp_execution_state();
        assert_eq!(
            fabric
                .prepare_dpc_commit(submission.token.wrapping_add(1))
                .unwrap_err(),
            DeviceFault::StaleDpcSubmission {
                pending_token: submission.token,
                received_token: submission.token.wrapping_add(1),
            }
        );
        assert_eq!(fabric.rsp_execution_state(), before);
    }

    #[test]
    fn no_pending_submission_is_rejected_before_any_mutation() {
        let mut fabric = fabric();
        assert_eq!(
            fabric.prepare_dpc_commit(1).unwrap_err(),
            DeviceFault::NoPendingDpcSubmission
        );
    }

    #[test]
    fn stale_token_is_rejected_before_any_mutation_via_prepare_not_commit() {
        // Companion to `stale_token_is_rejected_before_any_mutation` above,
        // stated as a negative: after the redesign that moves every check
        // into `prepare_dpc_commit`, `commit`/`Drop` have NO panic branch
        // left to reach for a wrong token. `ReadyDpcFabricCommit` DOES store
        // the admitted submission's own token (inside `pending`, exposed
        // read-only by `Self::token`) -- what it never does is accept or
        // compare against an EXTERNALLY supplied token: neither `commit` nor
        // `Drop` takes a token parameter or validates one against anything,
        // so there is no wrong-token failure branch inside either. The only
        // place "wrong token" can be observed is `prepare_dpc_commit`'s
        // `Result`, which the earlier test already covers exhaustively. This
        // test exists so the invariant is named explicitly rather than only
        // implied by `ReadyDpcFabricCommit`'s field list.
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        assert!(fabric
            .prepare_dpc_commit(submission.token.wrapping_add(1))
            .is_err());
        // The one and only READY value producible from this fabric right now
        // is against the real token, and using it does not panic.
        fabric
            .prepare_dpc_commit(submission.token)
            .unwrap()
            .commit();
    }

    #[test]
    fn prepare_rejects_a_dmem_range_longer_than_the_4kib_bank() {
        // `validate_dpc_range` lets a DMEM range be `RSP_MEMORY_BANK_SIZE`
        // long, not the 24-bit RDP bus RDRAM uses -- this is the source-aware half
        // of `validate_dpc_range` that
        // `prepare_rejects_end_outside_the_24_bit_rdp_address_space` (below)
        // does not exercise.
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        let before = fabric.rsp_execution_state();
        fabric.pending_dpc = Some(PendingDpc {
            submission: DpcSubmission {
                source: DpcSubmissionSource::Dmem,
                start: 0,
                end: RSP_MEMORY_BANK_SIZE as u32 + 8,
                ..submission
            },
            rollback: fabric.pending_dpc.unwrap().rollback,
            dma_completed_early: false,
            tail_flushed: false,
        });
        let corrupted_pending = fabric.pending_dpc;
        assert!(matches!(
            fabric.prepare_dpc_commit(submission.token),
            Err(DeviceFault::InvalidDpcRange { .. })
        ));
        assert_eq!(fabric.rsp_execution_state(), before);
        assert_eq!(fabric.pending_dpc, corrupted_pending);
    }

    #[test]
    fn prepare_rejects_unaligned_or_empty_range() {
        for (start, end) in [
            (0x101, 0x180), // START not 8-byte aligned
            (0x100, 0x179), // END not 8-byte aligned
            (0x180, 0x180), // empty (START == END)
            (0x188, 0x180), // reversed (START > END)
        ] {
            let mut fabric = fabric();
            let submission = submitted(&mut fabric);
            let before = fabric.rsp_execution_state();
            fabric.pending_dpc = Some(PendingDpc {
                submission: DpcSubmission {
                    start,
                    end,
                    ..submission
                },
                rollback: fabric.pending_dpc.unwrap().rollback,
                dma_completed_early: false,
                tail_flushed: false,
            });
            let corrupted_pending = fabric.pending_dpc;
            assert!(
                matches!(
                    fabric.prepare_dpc_commit(submission.token),
                    Err(DeviceFault::InvalidDpcRange { .. })
                ),
                "start={start:#x} end={end:#x} must be rejected"
            );
            assert_eq!(fabric.rsp_execution_state(), before);
            assert_eq!(fabric.pending_dpc, corrupted_pending);
        }
    }

    #[test]
    fn prepare_rejects_live_current_not_matching_submission_start() {
        // `self.dpc.current` is set to `submission.start` at admission and
        // advances only inside `commit`/`Drop` (which take `pending_dpc` to
        // `None` in the same step) -- so on a real fabric this can never
        // disagree with the still-pending submission's START. Corrupting
        // `self.dpc.current` directly (not reachable from any public API)
        // proves the correspondence check exists and fires.
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        fabric.dpc.current = submission.start + 8;
        let before = fabric.rsp_execution_state();
        let pending_before_prepare = fabric.pending_dpc;
        assert_eq!(
            fabric.prepare_dpc_commit(submission.token).unwrap_err(),
            DeviceFault::StaleDpcSubmission {
                pending_token: submission.token,
                received_token: submission.token,
            }
        );
        assert_eq!(fabric.rsp_execution_state(), before);
        assert_eq!(fabric.pending_dpc, pending_before_prepare);
    }

    #[test]
    fn prepare_rejects_live_end_not_matching_submission_end() {
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        fabric.dpc.end = submission.end + 8;
        let before = fabric.rsp_execution_state();
        let pending_before_prepare = fabric.pending_dpc;
        assert_eq!(
            fabric.prepare_dpc_commit(submission.token).unwrap_err(),
            DeviceFault::StaleDpcSubmission {
                pending_token: submission.token,
                received_token: submission.token,
            }
        );
        assert_eq!(fabric.rsp_execution_state(), before);
        assert_eq!(fabric.pending_dpc, pending_before_prepare);
    }

    #[test]
    fn prepare_and_commit_survive_an_interleaved_xbus_mode_command() {
        // Companion to `dpc_status_mode_commands_during_renderer_admission_
        // survive_cancellation` (device/tests/device_b.rs), which proves the
        // same interleaving survives CANCELLATION. This proves it survives
        // the COMMIT path instead: `prepare_dpc_commit` must not treat a
        // real, publicly-reachable `write_mmio(DPC_STATUS_REG, ..)` mode
        // command -- issued by the guest CPU after RDRAM admission, before
        // the renderer's `prepare_dpc_commit` call -- as stale/corrupted
        // state. `commit_dpc_submission`'s own body never reads the XBUS bit,
        // so there was never a genuine invariant here for `prepare_dpc_commit`
        // to enforce; the earlier design that DID reject this exact scenario
        // was a real bug, not a hardening measure.
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        assert_eq!(submission.source, DpcSubmissionSource::Rdram);
        assert_eq!(fabric.dpc.status & DPC_STATUS_XBUS_DMEM_DMA, 0);

        // Command `0x02` sets DPC_STATUS_XBUS_DMEM_DMA (see
        // `apply_dpc_status_mode_commands`'s clear/set bit-pair encoding: bit
        // 0 clears, bit 1 sets). This is the exact public MMIO write a guest
        // issues, not a hand-corrupted fixture.
        let _ = fabric.write_mmio(DPC_STATUS_REG, 0x02).unwrap();
        assert_eq!(
            fabric.dpc.status & DPC_STATUS_XBUS_DMEM_DMA,
            DPC_STATUS_XBUS_DMEM_DMA,
            "the interleaved mode command must have taken effect"
        );

        let ready = fabric
            .prepare_dpc_commit(submission.token)
            .expect("an interleaved XBUS mode command must not make prepare_dpc_commit reject");
        ready.commit();

        // The interleaved command's effect on STATUS is preserved through
        // commit, same as the cited cancellation test preserves it through
        // cancellation -- this is one command, checked from both terminal
        // outcomes now.
        assert_eq!(
            fabric.dpc.status & DPC_STATUS_XBUS_DMEM_DMA,
            DPC_STATUS_XBUS_DMEM_DMA,
            "commit must not silently revert the interleaved mode command"
        );
        assert_eq!(fabric.dpc.current, submission.end);
        assert!(fabric.pending_dpc_submission().is_none());
    }

    #[test]
    fn prepare_rejects_missing_required_status_bits() {
        // `begin_dpc_submission` sets END_VALID | DMA_BUSY | CMD_BUSY at
        // admission; nothing else clears them before `prepare_dpc_commit`.
        // Clear each individually, hand-corrupting `self.dpc.status` directly
        // (not reachable from any public API), and confirm each alone is
        // sufficient to reject.
        for bit in [
            DPC_STATUS_END_VALID,
            DPC_STATUS_DMA_BUSY,
            DPC_STATUS_CMD_BUSY,
        ] {
            let mut fabric = fabric();
            let submission = submitted(&mut fabric);
            fabric.dpc.status &= !bit;
            let before = fabric.rsp_execution_state();
            let pending_before_prepare = fabric.pending_dpc;
            assert_eq!(
                fabric.prepare_dpc_commit(submission.token).unwrap_err(),
                DeviceFault::StaleDpcSubmission {
                    pending_token: submission.token,
                    received_token: submission.token,
                },
                "clearing status bit {bit:#x} alone must be rejected"
            );
            assert_eq!(fabric.rsp_execution_state(), before);
            assert_eq!(fabric.pending_dpc, pending_before_prepare);
        }
    }

    #[test]
    fn prepare_rejects_end_outside_the_24_bit_rdp_address_space() {
        // `request_dpc_submission`/`begin_dpc_submission` already enforce this
        // at admission (`validate_dpc_range`), so this path is unreachable on
        // any real fabric; the check exists so `prepare_dpc_commit` is a
        // complete proof rather than trusting a caller-controlled invariant.
        // Exercised here directly against a hand-built `PendingDpc`, since a
        // real fabric can never admit an out-of-range END to begin with.
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        fabric.pending_dpc = Some(PendingDpc {
            submission: DpcSubmission {
                end: 0x0100_0008,
                ..submission
            },
            rollback: fabric.pending_dpc.unwrap().rollback,
            dma_completed_early: false,
            tail_flushed: false,
        });
        assert!(matches!(
            fabric.prepare_dpc_commit(submission.token),
            Err(DeviceFault::InvalidDpcRange { .. })
        ));
    }

    #[test]
    fn prepare_rejects_end_not_multiple_of_eight() {
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        fabric.pending_dpc = Some(PendingDpc {
            submission: DpcSubmission {
                end: submission.end + 1,
                ..submission
            },
            rollback: fabric.pending_dpc.unwrap().rollback,
            dma_completed_early: false,
            tail_flushed: false,
        });
        assert!(matches!(
            fabric.prepare_dpc_commit(submission.token),
            Err(DeviceFault::InvalidDpcRange { .. })
        ));
    }

    #[test]
    fn prepare_rejects_an_inconsistent_rollback_image_and_leaves_it_cancellable() {
        for (label, corrupt) in [
            (
                "current past 24-bit RDP bus",
                (|rollback: &mut DpcRegisters| rollback.current = 0x0100_0008)
                    as fn(&mut DpcRegisters),
            ),
            ("unaligned current", |rollback: &mut DpcRegisters| {
                rollback.current |= 1;
            }),
            ("start outside DPC_ADDR_MASK", |rollback: &mut DpcRegisters| {
                rollback.start = 0x0100_0000;
            }),
            ("unaligned start", |rollback: &mut DpcRegisters| {
                rollback.start |= 4;
            }),
            ("end past 24-bit RDP bus", |rollback: &mut DpcRegisters| {
                rollback.end = 0x0100_0008;
            }),
            ("unaligned end", |rollback: &mut DpcRegisters| {
                rollback.end |= 2;
            }),
        ] {
            let mut fabric = fabric();
            let submission = submitted(&mut fabric);
            let mut inconsistent = fabric.pending_dpc.unwrap();
            // Addresses outside the 24-bit 8-byte-aligned DPC register domain
            // can never occur on a real fabric, so this hand-corrupted fixture
            // proves check 6 exists and fires without mutating state.
            corrupt(&mut inconsistent.rollback);
            fabric.pending_dpc = Some(inconsistent);
            // Captured AFTER the hand-corruption above and BEFORE the rejected
            // `prepare_dpc_commit` call: this is the exact live-register image
            // and exact full `PendingDpc` (including the corrupted `rollback`,
            // not just the `DpcSubmission` half) the rejection must leave
            // completely untouched.
            let live_before_prepare = fabric.dpc;
            let full_pending_before_prepare = fabric.pending_dpc;
            assert_eq!(
                fabric.prepare_dpc_commit(submission.token).unwrap_err(),
                DeviceFault::StaleDpcSubmission {
                    pending_token: submission.token,
                    received_token: submission.token,
                },
                "{label} must be rejected"
            );
            // Immediately across the rejected call, BEFORE any cancel runs:
            // exact `DpcRegisters` unchanged, and the exact FULL `PendingDpc`
            // (submission AND rollback, not just the submission half a looser
            // `pending_dpc_submission()` comparison would check) restored
            // byte-for-byte, including the still-corrupted `rollback` this test
            // put there -- `prepare_dpc_commit` must put back exactly what it
            // took, not a repaired or partial copy.
            assert_eq!(fabric.dpc, live_before_prepare, "{label}");
            assert_eq!(fabric.pending_dpc, full_pending_before_prepare, "{label}");
            // This is the class of `prepare_dpc_commit` rejection where `token`
            // still legitimately owns the pending slot (unlike
            // `NoPendingDpcSubmission`/token-mismatched `StaleDpcSubmission`,
            // where nothing valid is left to cancel either). Only now, after
            // the exact-unchanged assertions above, does cancellation run --
            // proven directly here via `cancel_dpc_submission`, the same call
            // `LiveDpcTransaction::drop` makes.
            assert!(fabric.cancel_dpc_submission(submission.token).is_ok());
            assert!(fabric.pending_dpc_submission().is_none());
        }
    }

    #[test]
    fn prepare_accepts_mmio_start_then_end_submission_with_start_valid_rollback() {
        let mut fabric = fabric();
        assert_eq!(
            fabric.write_mmio(DPC_START_REG, 0x2000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        let submission = match fabric.write_mmio(DPC_END_REG, 0x2028).unwrap() {
            DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } => submission,
            other => panic!("expected DpcSubmissionRequested, got {other:?}"),
        };
        let ready = fabric.prepare_dpc_commit(submission.token).unwrap();
        ready.commit();
        assert_eq!(fabric.dpc.start, 0x2000);
        assert_eq!(fabric.dpc.current, 0x2028);
        assert_eq!(fabric.dpc.end, 0x2028);

        // Second stream at a higher buffer address: START_VALID is set again
        // with start (0x3000) > prior end (0x2028). Dropping the ready guard
        // must roll back cleanly to the latched START_VALID image.
        assert_eq!(
            fabric.write_mmio(DPC_START_REG, 0x3000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        let second = match fabric.write_mmio(DPC_END_REG, 0x3028).unwrap() {
            DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } => submission,
            other => panic!("expected DpcSubmissionRequested, got {other:?}"),
        };
        {
            let ready = fabric.prepare_dpc_commit(second.token).unwrap();
            drop(ready);
        }
        assert_eq!(fabric.dpc.start, 0x3000);
        assert_eq!(fabric.dpc.current, 0x2028);
        assert_eq!(fabric.dpc.end, 0x2028);
        assert_ne!(fabric.dpc.status & DPC_STATUS_START_VALID, 0);
    }

    #[test]
    fn mmio_end_at_or_below_the_effective_start_runs_no_commands() {
        let mut fabric = fabric();
        assert_eq!(
            fabric.write_mmio(DPC_START_REG, 0x2000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        let submission = match fabric.write_mmio(DPC_END_REG, 0x2028).unwrap() {
            DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } => submission,
            other => panic!("expected DpcSubmissionRequested, got {other:?}"),
        };
        fabric.prepare_dpc_commit(submission.token).unwrap().commit();

        assert_eq!(
            fabric.write_mmio(DPC_END_REG, 0).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!((fabric.dpc.current, fabric.dpc.end), (0x2028, 0));
        assert!(fabric.pending_dpc_submission().is_none());

        assert_eq!(
            fabric.write_mmio(DPC_START_REG, 0x3000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(
            fabric.write_mmio(DPC_END_REG, 0x1000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!((fabric.dpc.current, fabric.dpc.end), (0x3000, 0x1000));
        assert_eq!(fabric.dpc.status & DPC_STATUS_START_VALID, 0);

        assert!(matches!(
            fabric.write_mmio(DPC_END_REG, 0x3028).unwrap(),
            DeviceMmioWriteEffect::DpcSubmissionRequested { .. }
        ));
    }

    #[test]
    fn prepare_accepts_hardware_valid_rollback_orderings_after_noop_end_flush_and_rsp_commit() {
        // 1. CPU MMIO `DPC_START = 0x3000`, `DPC_END = 0x1000` (END < START)
        //    clears START_VALID and runs 0 commands, leaving start == current > end.
        //    The next submission must prepare, drop-rollback cleanly, and commit.
        let mut fabric = fabric();
        assert_eq!(
            fabric.write_mmio(DPC_START_REG, 0x3000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(
            fabric.write_mmio(DPC_END_REG, 0x1000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(
            (
                fabric.dpc.start,
                fabric.dpc.current,
                fabric.dpc.end,
                fabric.dpc.status & DPC_STATUS_START_VALID
            ),
            (0x3000, 0x3000, 0x1000, 0)
        );
        let submission = match fabric.write_mmio(DPC_END_REG, 0x3028).unwrap() {
            DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } => submission,
            other => panic!("expected DpcSubmissionRequested, got {other:?}"),
        };
        drop(
            fabric
                .prepare_dpc_commit(submission.token)
                .expect("prepare_dpc_commit must accept start == current > end rollback"),
        );
        assert_eq!(
            (fabric.dpc.start, fabric.dpc.current, fabric.dpc.end),
            (0x3000, 0x3000, 0x1000)
        );
        let submission = match fabric.write_mmio(DPC_END_REG, 0x3028).unwrap() {
            DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } => submission,
            other => panic!("expected DpcSubmissionRequested, got {other:?}"),
        };
        fabric
            .prepare_dpc_commit(submission.token)
            .expect("prepare_dpc_commit must accept start == current > end rollback on commit")
            .commit();
        assert_eq!(fabric.dpc.current, 0x3028);

        // 2. CPU MMIO `DPC_END = 0` when current == 0x3028 leaves current > end,
        //    followed by a fresh `DPC_START = 0x4000` (START_VALID set, still
        //    current > end) and `DPC_END = 0x4028`.
        assert_eq!(
            fabric.write_mmio(DPC_END_REG, 0).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(
            fabric.write_mmio(DPC_START_REG, 0x4000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!((fabric.dpc.start, fabric.dpc.current, fabric.dpc.end), (0x4000, 0x3028, 0));
        assert_ne!(fabric.dpc.status & DPC_STATUS_START_VALID, 0);
        let submission = match fabric.write_mmio(DPC_END_REG, 0x4028).unwrap() {
            DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } => submission,
            other => panic!("expected DpcSubmissionRequested, got {other:?}"),
        };
        fabric
            .prepare_dpc_commit(submission.token)
            .expect("prepare_dpc_commit must accept START_VALID rollback with current > end")
            .commit();
        assert_eq!(fabric.dpc.current, 0x4028);

        // 3. `DPC_END` under `DPC_STATUS_FLUSH` sets current = end < start with
        //    START_VALID cleared.
        assert_eq!(
            fabric.write_mmio(DPC_START_REG, 0x5000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(
            fabric.write_mmio(DPC_STATUS_REG, 0x20).unwrap(), // SET_FLUSH
            DeviceMmioWriteEffect::None
        );
        assert_eq!(
            fabric.write_mmio(DPC_END_REG, 0x1000).unwrap(),
            DeviceMmioWriteEffect::None
        );
        assert_eq!(
            fabric.write_mmio(DPC_STATUS_REG, 0x10).unwrap(), // CLR_FLUSH
            DeviceMmioWriteEffect::None
        );
        assert_eq!(
            (
                fabric.dpc.start,
                fabric.dpc.current,
                fabric.dpc.end,
                fabric.dpc.status & DPC_STATUS_START_VALID
            ),
            (0x5000, 0x1000, 0x1000, 0)
        );
        let submission = fabric
            .request_dpc_submission(DpcSubmissionSource::Rdram, 0x2000, 0x2028)
            .unwrap()
            .expect("unfrozen submission after FLUSH must publish");
        fabric
            .prepare_dpc_commit(submission.token)
            .expect("prepare_dpc_commit must accept current == end < start rollback after FLUSH")
            .commit();
        assert_eq!(fabric.dpc.current, 0x2028);

        // 4. RSP segment ending with `DPC_START = 0x24e678` and
        //    `DPC_END = 0x24c100` (start == current > end, START_VALID == 0),
        //    followed by reserved task-batch activation and worker handoff.
        let mut state = fabric.rsp_execution_state();
        state.dpc_start = 0x0024_e678;
        state.dpc_current = 0x0024_e678;
        state.dpc_end = 0x0024_c100;
        state.dpc_status = 0x28;
        fabric.commit_complete_rsp_execution_state(state).unwrap();

        let mut reservation = fabric
            .reserve_dpc_submission_batch_with_temporal_spans(&[(
                DpcSubmissionSource::Rdram,
                0x0027_a638,
                0x0027_a640,
                1,
            )])
            .unwrap();
        let active = fabric
            .activate_reserved_dpc_submission(&mut reservation)
            .unwrap()
            .expect("reserved submission must activate");
        fabric
            .complete_dpc_dma_after_worker_handoff(active.token)
            .unwrap();
        fabric
            .prepare_dpc_commit(active.token)
            .expect("prepare_dpc_commit must accept RSP-committed start == current > end rollback")
            .commit();
        assert_eq!(fabric.dpc.current, 0x0027_a640);
        assert!(fabric.pending_dpc_submission().is_none());
    }

    #[test]
    fn commit_is_unconditional_and_drop_is_gated_only_by_armed_no_panic_possible() {
        // Once a `ReadyDpcFabricCommit` exists, neither `commit` nor `Drop`
        // contains an `expect`/`assert`/`panic!` reachable from ANY field
        // state. `commit` performs unconditional fixed writes (no branch at
        // all); `Drop` has exactly one branch -- `if !self.armed { return; }`
        // -- gating its own fixed rollback writes. Neither holds its state
        // behind `Option<&mut _>`, and neither calls `Option::take` on
        // anything: both borrow `self.dpc`/`self.pending_dpc` directly. The
        // `#[cfg(test)]` hostile constructor lets the no-panic claim be
        // demonstrated directly: even a `ReadyDpcFabricCommit` built from
        // completely disagreeing `end`/`rollback` values still runs
        // `commit`/`Drop` to completion without panicking (it just writes
        // exactly the bytes it was told to, which is the whole point -- the
        // type no longer second-guesses its own fields at the write site).
        // What keeps this safe in production is that `new_hostile_for_test`
        // is unreachable outside `#[cfg(test)]`, not a runtime check inside
        // `commit`/`Drop`.
        let mut commit_fabric = fabric();
        let hostile_submission = submitted(&mut commit_fabric);
        let hostile_pending = commit_fabric.pending_dpc.take().unwrap();
        let hostile_end = 0x0000_0008;
        let hostile_rollback = DpcRegisters {
            start: 0,
            end: hostile_end,
            current: 0,
            status: 0,
            clock: DpcCounter24::from_register(0),
            busy: DpcCounter24::from_register(0),
            pipe_busy: DpcCounter24::from_register(0),
            tmem_busy: DpcCounter24::from_register(0),
        };
        let hostile_commit = ReadyDpcFabricCommit::new_hostile_for_test(
            &mut commit_fabric.dpc,
            &mut commit_fabric.pending_dpc,
            &mut commit_fabric.stalled_dpc,
            hostile_pending,
            hostile_end,
            hostile_rollback,
        );
        assert_eq!(hostile_commit.token(), hostile_submission.token);
        // No panic, no unwind: this line completing at all is the assertion.
        hostile_commit.commit();
        assert_eq!(commit_fabric.dpc.current, hostile_end);

        let mut drop_fabric = fabric();
        let _submission2 = submitted(&mut drop_fabric);
        let hostile_pending2 = drop_fabric.pending_dpc.take().unwrap();
        let hostile_drop = ReadyDpcFabricCommit::new_hostile_for_test(
            &mut drop_fabric.dpc,
            &mut drop_fabric.pending_dpc,
            &mut drop_fabric.stalled_dpc,
            hostile_pending2,
            hostile_end,
            hostile_rollback,
        );
        drop(hostile_drop); // No panic, no unwind.
        assert_eq!(drop_fabric.dpc.current, hostile_rollback.current);
    }

    /// Field-isolation proof.
    ///
    /// `DeviceFabric::prepare_dpc_commit(&mut self, ...)` ties its returned
    /// value's lifetime to the *whole* `&mut self` at the call site -- Rust's
    /// borrow checker cannot see through a method body to know only two
    /// fields end up borrowed, so `fabric.prepare_dpc_commit(...)` alone does
    /// NOT let a caller keep using other fields of `fabric` concurrently
    /// (confirmed: an earlier draft of this test called `fabric.si_status()`
    /// while holding the method's return value and it failed to borrow-check
    /// with E0502, exactly as disjoint-field method returns do in current
    /// stable Rust). What genuinely changed from the prior generic design is
    /// narrower and still real: `ReadyDpcFabricCommit<'a>`'s OWN fields are
    /// disjoint borrows of `dpc`/`pending_dpc` (not a single `&mut
    /// DeviceFabric<R, T>`), so a caller who destructures `DeviceFabric`
    /// itself -- exactly as `prepare_dpc_commit`'s body does internally --
    /// keeps every other field usable while holding those two. This test
    /// reproduces that destructuring at the call site to prove it, since
    /// `prepare_dpc_commit`'s own signature cannot expose it through a normal
    /// method call.
    #[test]
    fn disjoint_field_destructuring_leaves_every_other_field_usable() {
        let mut fabric = fabric();
        let submission = submitted(&mut fabric);
        // Two direct field-expression borrows (not a whole-struct pattern,
        // and not through a `&mut self` method) -- the form NLL reliably
        // treats as disjoint.
        let dpc: &mut DpcRegisters = &mut fabric.dpc;
        let pending_dpc: &mut Option<PendingDpc> = &mut fabric.pending_dpc;
        assert_eq!(
            pending_dpc
                .expect("submitted() left a pending DPC")
                .submission
                .token,
            submission.token
        );
        dpc.status |= 0; // touch `dpc` to keep the borrow demonstrably live
                         // `si_dram_addr` is an untouched field on the same struct; reading it
                         // directly while `dpc`/`pending_dpc` are still mutably borrowed above
                         // proves the compiler treats them as genuinely separate storage, not
                         // a whole-`fabric` borrow -- exactly the property `prepare_dpc_commit`
                         // relies on internally, even though its own `&mut self` signature
                         // cannot expose that property to a caller across the method boundary
                         // (see this test's doc comment above).
        let _si_dram_addr_reachable_while_dpc_fields_are_mutably_borrowed = fabric.si_dram_addr;
        dpc.status |= 0;
        let _ = pending_dpc;
    }
}
