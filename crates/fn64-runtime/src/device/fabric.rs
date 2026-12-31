use super::*;

/// Exact AI DAC sample period selected by the television clock and
/// `AI_DACRATE`. The physical sample rate is
/// `video_clock_hz / dacrate_plus_one`; retaining the rational avoids
/// accumulating the remainder discarded by an integer-Hz compatibility API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiSamplePeriod {
    video_clock_hz: u32,
    dacrate_plus_one: u32,
}

impl AiSamplePeriod {
    pub const fn new(video_clock_hz: u32, dacrate_plus_one: u32) -> Self {
        assert!(video_clock_hz != 0, "AI video clock must be nonzero");
        assert!(dacrate_plus_one != 0, "AI DAC period must be nonzero");
        assert!(
            video_clock_hz >= dacrate_plus_one,
            "AI sample rate must be at least one hertz"
        );
        Self {
            video_clock_hz,
            dacrate_plus_one,
        }
    }

    /// Compatibility representation for APIs that can carry only whole Hz.
    pub const fn floor_hz(self) -> u32 {
        self.video_clock_hz / self.dacrate_plus_one
    }

    pub const fn video_clock_hz(self) -> u32 {
        self.video_clock_hz
    }

    pub const fn dacrate_plus_one(self) -> u32 {
        self.dacrate_plus_one
    }
}

pub struct DeviceFabric<R: RomStorage, T: PiTimingModel> {
    pub(crate) now: crate::EmulatedInstant,
    pub(crate) pi_dma: PiDma<R>,
    pub(crate) pi_timing: T,
    pub(crate) pi_dram_addr: RdramAddr,
    pub(crate) pi_cart_addr: u32,
    pub(crate) pi_status: u32,
    pub(crate) cart_write: Option<PiCartWrite>,
    pub(crate) mi_pending: u32,
    pub(crate) mi_mask: u32,
    pub(crate) mi_interrupt_occurrences: [Option<InterruptOccurrence>; 6],
    pub(crate) pi_domain1: PiDomainTiming,
    pub(crate) pi_domain2: PiDomainTiming,
    pub(crate) pending_pi: Option<PendingPi>,
    /// Monotonic count of completed cartridge-ROM-to-RDRAM PI DMAs.
    /// Simulation-owned and serialized in save states so deferred runtime
    /// save-chip discovery rescans only after real ROM bytes land in RDRAM,
    /// never on Domain-2 transfers or failed starts.
    pub(crate) completed_rom_to_rdram_dmas: u64,
    pub(crate) ai_dram_addr: RdramAddr,
    pub(crate) ai_control: u32,
    pub(crate) ai_dacrate: u32,
    pub(crate) ai_bitrate: u32,
    pub(crate) current_ai: Option<PendingAi>,
    pub(crate) queued_ai: Option<QueuedAi>,
    pub(crate) ai_dma_address_carry: bool,
    pub(crate) next_ai_dma_id: u64,
    pub(crate) dpc: DpcRegisters,
    pub(crate) pending_dpc: Option<PendingDpc>,
    /// A known-width command parked mid-arrival, awaiting a later END.
    /// Distinct from `pending_dpc`: nothing is in flight, but the DP is
    /// architecturally busy and CURRENT names the stalled command.
    pub(crate) stalled_dpc: Option<StalledDpc>,
    /// Handed-off DPC batches awaiting their deterministic retirement
    /// deadline, in strictly nondecreasing deadline order. Every entry but
    /// the last is redeemed; at most one ticket is outstanding at a time.
    pub(crate) pending_dpc_retirements: VecDeque<PendingDpcRetirement>,
    /// Early per-target-run publication events belonging to outstanding DPC
    /// retirements, ordered by `(deadline, event_token)`.
    pub(crate) pending_dpc_publications: VecDeque<PendingDpcPublication>,
    pub(crate) si_dram_addr: RdramAddr,
    pub(crate) diagnostics: DiagnosticRegisters,
    pub(crate) si_word_addr: u16,
    pub(crate) si_word_data: u32,
    pub(crate) si_dma_error: bool,
    pub(crate) pending_si: Option<PendingSi>,
    pub(crate) si_latency_override: Option<Cycles>,
    pub(crate) pif_control_latency: Cycles,
    pub(crate) pif_ram: [u8; 64],
    pub(crate) pif_latch: PifDmaLatch,
    pub(crate) rsp_memory: RspMemory,
    pub(crate) sp_mem_addr: RspMemAddr,
    pub(crate) sp_dram_addr: RdramAddr,
    pub(crate) sp_dma_readback: SpDmaReadback,
    pub(crate) sp_status: u32,
    pub(crate) sp_pc: u32,
    pub(crate) sp_semaphore: bool,
    pub(crate) active_sp_dma: Option<PendingSpDma>,
    pub(crate) queued_sp_dma: Option<SpDmaRequest>,
    pub(crate) sp_dma_setup_cycles: Cycles,
    pub(crate) vi_registers: [u32; 14],
    pub(crate) tv_type: Option<TvType>,
    pub(crate) vi_field_interval: Option<Cycles>,
    pub(crate) vi_epoch: crate::EmulatedInstant,
    pub(crate) pending_vi: Option<u64>,
    pub(crate) pending_sp: Option<u64>,
    /// [`SpYieldResponse::RunsToCompletion`] whenever `pending_sp` is empty.
    pub(crate) sp_yield_response: SpYieldResponse,
    /// The FullSync that the completion plan of `pending_sp` put in `pending_dp`.
    /// Empty when the DP slot belongs to anything else.
    pub(crate) sp_full_sync: Option<u64>,
    pub(crate) pending_dp: Option<u64>,
    pub(crate) events: BTreeMap<(crate::EmulatedInstant, u64), DeviceEvent>,
    pub(crate) next_event_sequence: u64,
    pub(crate) trace: Vec<DeviceTraceEvent>,
    pub(crate) trace_enabled: bool,
    pub(crate) trace_summary: DeviceTraceSummary,
    pub(crate) next_trace_sequence: u64,
}

impl<R: RomStorage, T: PiTimingModel> DeviceFabric<R, T> {
    pub fn new(pi_dma: PiDma<R>, pi_timing: T) -> Self {
        Self {
            now: crate::EmulatedInstant::ZERO,
            pi_dma,
            pi_timing,
            pi_dram_addr: RdramAddr::from_offset(0),
            pi_cart_addr: 0,
            pi_status: 0,
            cart_write: None,
            mi_pending: 0,
            mi_mask: 0,
            mi_interrupt_occurrences: [None; 6],
            pi_domain1: PiDomainTiming::default(),
            pi_domain2: PiDomainTiming::default(),
            pending_pi: None,
            completed_rom_to_rdram_dmas: 0,
            ai_dram_addr: RdramAddr::from_offset(0),
            ai_control: 0,
            ai_dacrate: 0,
            ai_bitrate: 15, // Post-IPL clock profile, HARDWARE-AMBIGUITY §67.
            current_ai: None,
            queued_ai: None,
            ai_dma_address_carry: false,
            next_ai_dma_id: 1,
            dpc: DpcRegisters {
                start: 0,
                end: 0,
                current: 0,
                status: 0,
                clock: DpcCounter24::ZERO,
                busy: DpcCounter24::ZERO,
                pipe_busy: DpcCounter24::ZERO,
                tmem_busy: DpcCounter24::ZERO,
            },
            pending_dpc: None,
            stalled_dpc: None,
            pending_dpc_retirements: VecDeque::new(),
            pending_dpc_publications: VecDeque::new(),
            si_dram_addr: RdramAddr::from_offset(0),
            diagnostics: DiagnosticRegisters::default(),
            si_word_addr: 0,
            si_word_data: 0,
            si_dma_error: false,
            pending_si: None,
            si_latency_override: None,
            // Hardware 4-byte WR4B direct PIF write latency: 2,150 RCP cycles
            // at 62.5 MHz = 3,225 VR4300 master cycles at 93.75 MHz (ISC ares
            // `n64/si/io.cpp` `Queue::SI_BUS_Write = 2150 * 3`).
            pif_control_latency: super::si_timing::PIF_WORD_WRITE_CYCLES,
            pif_ram: [0; 64],
            pif_latch: PifDmaLatch::default(),
            rsp_memory: RspMemory::new(),
            sp_mem_addr: RspMemAddr::default(),
            sp_dram_addr: RdramAddr::from_offset(0),
            sp_dma_readback: SpDmaReadback::RESET,
            sp_status: SP_STATUS_HALT,
            sp_pc: 0,
            sp_semaphore: false,
            active_sp_dma: None,
            queued_sp_dma: None,
            sp_dma_setup_cycles: Cycles::new(12),
            vi_registers: {
                let mut registers = [0; 14];
                // libdragon's permissively licensed public VI register
                // definitions name 0x3ff as VI_V_INTR_DEFAULT. A separate
                // public-debugger reset observation agrees. Keeping this in
                // the register image matters: zero would request line zero,
                // not represent an unprogrammed vertical interrupt.
                registers[3] = 0x3ff;
                registers
            },
            tv_type: None,
            vi_field_interval: None,
            vi_epoch: crate::EmulatedInstant::ZERO,
            pending_vi: None,
            pending_sp: None,
            sp_yield_response: SpYieldResponse::RunsToCompletion,
            sp_full_sync: None,
            pending_dp: None,
            events: BTreeMap::new(),
            next_event_sequence: 0,
            trace: Vec::new(),
            trace_enabled: true,
            trace_summary: DeviceTraceSummary::default(),
            next_trace_sequence: 0,
        }
    }

    pub const fn now(&self) -> crate::EmulatedInstant {
        self.now
    }

    /// A parked tail is architecturally busy: hardware reads DP busy
    /// mid-command, and reporting idle would let software issue a
    /// conflicting START/END believing the pipe is free.
    pub(crate) fn dp_busy(&self) -> bool {
        self.pending_dp.is_some()
            || self.pending_dpc.is_some()
            || self.stalled_dpc.is_some()
            || !self.pending_dpc_retirements.is_empty()
    }

    /// The one way device time moves. DP busy state changes only at the
    /// current instant, so it is constant across `[now, to)` and the DPC
    /// counters accrue exactly before the clock moves.
    pub(crate) fn move_now_to(&mut self, to: crate::EmulatedInstant) {
        assert!(to >= self.now, "device time cannot move backwards");
        let dp_busy = self.dp_busy();
        self.dpc.accrue(self.now, to, dp_busy);
        self.now = to;
        crate::rcp_trace::clock(to.get());
        self.expire_cart_write(Cycles::ZERO);
    }

    /// Sample PI release at an interior CPU access without advancing other
    /// devices or charging the executor a second time at the checkpoint.
    pub fn expire_cart_write(&mut self, elapsed: Cycles) {
        if self.cart_write.is_some_and(|pending| {
            pending.expires_at <= self.now.checked_add(elapsed).expect("PI I/O clock overflow")
        }) {
            self.cart_write = None;
        }
    }

    /// Direct stores leave the first word on the PI bus until a cart read
    /// or bus release. They never modify the installed ROM. See the MIT
    /// n64-systemtest cart_memory/write tests and HARDWARE-AMBIGUITY.
    pub fn post_cart_write(&mut self, word: u32, elapsed: Cycles) {
        self.expire_cart_write(elapsed);
        if self.cart_write.is_none() {
            let duration = Cycles::new(RcpPiTiming::direct_word_read_cycles(self.pi_domain1));
            let expires_at = self
                .now
                .checked_add(elapsed)
                .and_then(|start| start.checked_add(duration))
                .expect("PI I/O deadline overflow");
            self.pi_dma.latch_bus_word(word);
            self.cart_write = Some(PiCartWrite { word, expires_at });
        }
    }

    /// A CPU cart read completes the outstanding programmed I/O transfer.
    pub fn take_cart_write(&mut self) -> Option<u32> {
        self.cart_write.take().map(|pending| pending.word)
    }

    /// PI busy bits as recorded in [`DeviceSnapshot::pi_status`].
    pub(crate) fn pi_status_word(&self) -> u32 {
        self.pi_status | if self.cart_write.is_some() { PI_STATUS_IO_BUSY } else { 0 }
    }

    /// `PI_STATUS` as a guest read sees it. Bit 3 is the PI interrupt level
    /// before the MI mask (ISC ares, `n64/pi/io.cpp`, `PI::ioRead`).
    pub(crate) fn guest_pi_status_word(&self) -> u32 {
        let interrupt = if self.interrupt_pending(InterruptSource::Pi) {
            PI_STATUS_INTERRUPT
        } else {
            0
        };
        self.pi_status_word() | interrupt
    }

    /// Mutable access to the one PI storage engine for synchronous save-chip
    /// protocols and host configuration. Timed transfers still enter through
    /// [`Self::start_pi_dma`] or [`Self::write_mmio`].
    pub fn pi_dma_mut(&mut self) -> &mut PiDma<R> {
        &mut self.pi_dma
    }

    /// Immutable access to the PI storage engine's typed observation history.
    /// Mutating save protocols continue to use [`Self::pi_dma_mut`].
    pub fn pi_dma(&self) -> &PiDma<R> {
        &self.pi_dma
    }

    pub const fn pending_pi_request(&self) -> Option<PiDmaRequest> {
        match self.pending_pi {
            Some(pending) => Some(pending.request),
            None => None,
        }
    }

    pub const fn pending_si_request(&self) -> Option<SiDmaRequest> {
        match self.pending_si {
            Some(PendingSi::Dma { request, .. }) => Some(request),
            Some(PendingSi::PifControl { .. }) | None => None,
        }
    }

    /// Whether an SI DMA of `kind` runs PIF commands when it completes. A
    /// write only stores and parses the frame; a read runs a pending CIC
    /// challenge or the parsed Joybus frame; a Controller Manager transfer
    /// always runs its own staged frame. Every place that asks "does this SI
    /// event execute the PIF?" (commit, input gate, pending-poll query,
    /// same-cycle DPC ordering) answers through this one predicate.
    pub(crate) fn si_dma_runs_pif(&self, kind: SiDmaKind) -> bool {
        self.pif_latch.runs_pif(kind, &self.pif_ram)
    }

    /// The PIF command image the pending SI transaction will execute at its
    /// deadline, without mutating the fabric. `None` when no pending
    /// transaction runs PIF commands (idle, a write, a read with nothing
    /// parsed, or boot PIF control).
    ///
    /// This lets the owner of an authoritative input source decide whether the
    /// deadline is a controller-read poll *before* committing it; once the
    /// event has fired the PIF has already sampled its input.
    pub fn pending_pif_execution(&self) -> Option<PendingPifExecution> {
        let Some(PendingSi::Dma { token, request, .. }) = self.pending_si else {
            return None;
        };
        if !self.si_dma_runs_pif(request.kind) {
            return None;
        }
        let (deadline, event_key) = self
            .events
            .iter()
            .find_map(|(key, event)| match event {
                DeviceEvent::Si { token: event_token } if *event_token == token => {
                    Some((key.0, *key))
                }
                _ => None,
            })
            .expect("pending SI transaction has no scheduled completion event");
        let first_in_event_order = self
            .events
            .first_key_value()
            .is_some_and(|(first, _)| *first == event_key);
        Some(PendingPifExecution {
            deadline,
            image: self.pif_ram,
            first_in_event_order,
        })
    }

    /// True when any scheduled event at `deadline` is ordered strictly before
    /// an unredeemed `DpcPublish` or `DpcRetire` at the same `deadline`
    /// (for example `PI -> DpcRetire`, `PI -> DpcPublish`, or
    /// `SP DMA -> SI -> DpcRetire` sharing one cycle).
    pub fn has_pending_event_before_unjoined_dpc_at(
        &self,
        deadline: crate::EmulatedInstant,
    ) -> bool {
        let first_unjoined_dpc = self
            .pending_dpc_publications
            .iter()
            .filter(|entry| !entry.redeemed && entry.deadline == deadline)
            .map(|entry| (entry.deadline, entry.event_token))
            .chain(
                self.pending_dpc_retirements
                    .iter()
                    .filter(|entry| !entry.redeemed && entry.deadline == deadline)
                    .map(|entry| (entry.deadline, entry.token)),
            )
            .min();
        let Some(dpc_key) = first_unjoined_dpc else {
            return false;
        };
        self.events
            .first_key_value()
            .is_some_and(|(&first_key, _)| first_key.0 == deadline && first_key < dpc_key)
    }

    /// True when a pending PIF-executing SI event at `deadline` is ordered
    /// strictly before an unjoined DPC retirement at the same `deadline`
    /// (for example `SP DMA -> SI -> DPC retirement` sharing one cycle).
    pub fn has_pending_pif_before_unjoined_dpc_at(
        &self,
        deadline: crate::EmulatedInstant,
    ) -> bool {
        let Some(PendingSi::Dma { token, request, .. }) = self.pending_si else {
            return false;
        };
        if !self.si_dma_runs_pif(request.kind) {
            return false;
        }
        let Some(si_key) = self.events.iter().find_map(|(key, event)| match event {
            DeviceEvent::Si { token: event_token }
                if *event_token == token && key.0 == deadline =>
            {
                Some(*key)
            }
            _ => None,
        }) else {
            return false;
        };
        self.pending_dpc_retirements.iter().any(|retirement| {
            !retirement.redeemed
                && retirement.deadline == deadline
                && si_key < (retirement.deadline, retirement.token)
        })
    }

    pub fn snapshot(&self) -> DeviceSnapshot {
        DeviceSnapshot {
            now: self.now,
            pi_dram_addr: self.pi_dram_addr,
            pi_cart_addr: self.pi_cart_addr,
            pi_status: self.pi_status_word(),
            ai_status: self.ai_status(),
            ai_length: self.ai_length(),
            ai_dram_addr: self.ai_dram_addr,
            ai_control: self.ai_control,
            ai_dacrate: self.ai_dacrate,
            ai_bitrate: self.ai_bitrate,
            si_dram_addr: self.si_dram_addr,
            si_status: self.si_status(),
            vi_current: self.vi_current(),
            vi_intr: self.vi_registers[3],
            vi_v_sync: self.vi_registers[6],
            tv_type: self.tv_type,
            vi_field_interval: self.vi_field_interval,
            sp_busy: self.pending_sp.is_some(),
            sp_status: self.sp_status(),
            sp_mem_addr: self.sp_mem_addr,
            sp_dram_addr: self.sp_dram_addr,
            sp_imem_generation: self.rsp_memory.imem_generation(),
            dp_busy: self.dp_busy(),
            dpc_start: self.dpc.start,
            dpc_end: self.dpc.end,
            dpc_current: self.dpc.current,
            dpc_status: self.dpc.status,
            dpc_clock: self.dpc.clock.get(),
            dpc_busy: self.dpc.busy.get(),
            dpc_pipe_busy: self.dpc.pipe_busy.get(),
            dpc_tmem_busy: self.dpc.tmem_busy.get(),
            pending_dpc: self.pending_dpc.map(|pending| pending.submission),
            mi_pending: self.mi_pending,
            mi_mask: self.mi_mask,
            pi_domain1: self.pi_domain1,
            pi_domain2: self.pi_domain2,
        }
    }

    /// Every scheduled device event, earliest first.
    pub fn scheduled_events(&self) -> impl Iterator<Item = ScheduledDeviceEventSnapshot> + '_ {
        self.events
            .iter()
            .map(|(&(at, sequence), event)| {
                let (token, kind) = match *event {
                    DeviceEvent::Pi { token } => (token, ScheduledDeviceEventKind::Pi),
                    DeviceEvent::Ai { token } => (token, ScheduledDeviceEventKind::Ai),
                    DeviceEvent::Si { token } => (token, ScheduledDeviceEventKind::Si),
                    DeviceEvent::PifControl { token } => {
                        (token, ScheduledDeviceEventKind::PifControl)
                    }
                    DeviceEvent::SpDma { token } => (token, ScheduledDeviceEventKind::SpDma),
                    DeviceEvent::Vi { token } => (token, ScheduledDeviceEventKind::Vi),
                    DeviceEvent::Sp { token, raw_break } => (token, if raw_break {
                        ScheduledDeviceEventKind::RawBreak
                    } else {
                        ScheduledDeviceEventKind::Sp
                    }),
                    DeviceEvent::SpSignal { token, command } => {
                        (token, ScheduledDeviceEventKind::SpSignal(command))
                    }
                    DeviceEvent::Dp { token } => (token, ScheduledDeviceEventKind::Dp),
                    DeviceEvent::DpcPublish { token, .. } => {
                        (token, ScheduledDeviceEventKind::DpcPublish)
                    }
                    DeviceEvent::DpcRetire { token } => {
                        (token, ScheduledDeviceEventKind::DpcRetire)
                    }
                };
                ScheduledDeviceEventSnapshot {
                    at,
                    sequence,
                    token,
                    kind,
                }
            })
    }

    pub fn evidence_snapshot(&mut self) -> DeviceEvidenceSnapshot {
        let pi_timing_policy = self.pi_timing.evidence_bytes();
        assert!(
            !pi_timing_policy.is_empty(),
            "PiTimingModel::evidence_bytes must identify every future-affecting timing policy"
        );
        let scheduled_events = self.scheduled_events().collect();
        let pending_eeprom_write = self.pi_dma.pending_eeprom_write_snapshot();
        let save_bytes = self.pi_dma.save_snapshot_bytes();
        DeviceEvidenceSnapshot {
            guest: self.snapshot(),
            pi_timing_policy,
            pi_buffer: self.pi_dma.buffer,
            cart_write: self.cart_write,
            pi_bus_latch: self.pi_dma.bus_latch,
            diagnostics: self.diagnostics.clone(),
            si_word_addr: self.si_word_addr,
            si_word_data: self.si_word_data,
            pending_pi: self.pending_pi.map(|pending| PendingPiSnapshot {
                token: pending.token,
                request: pending.request,
                blocks: match pending.bytes {
                    PiBytes::Blocks(progress) => Some(progress),
                    PiBytes::AtCompletion | PiBytes::Moved => None,
                },
            }),
            current_ai: self.current_ai.map(|pending| PendingAiSnapshot {
                paused_remaining: pending.paused_remaining,
                id: pending.id,
                token: pending.token,
                request: pending.request,
                started_at: pending.started_at,
                deadline: pending.deadline,
            }),
            queued_ai: self.queued_ai.map(|queued| QueuedAiSnapshot {
                id: queued.id,
                request: queued.request,
            }),
            ai_dma_address_carry: self.ai_dma_address_carry,
            pending_dpc: self.pending_dpc.map(|pending| PendingDpcSnapshot {
                submission: pending.submission,
                rollback_start: pending.rollback.start,
                rollback_end: pending.rollback.end,
                rollback_current: pending.rollback.current,
                rollback_status: pending.rollback.status,
                tail_flushed: pending.tail_flushed,
            }),
            pending_si: self.pending_si.map(|pending| match pending {
                PendingSi::Dma {
                    token,
                    request,
                    staged_write,
                } => PendingSiSnapshot::Dma {
                    token,
                    request,
                    staged_write,
                },
                PendingSi::PifControl { token, command } => {
                    PendingSiSnapshot::PifControl { token, command }
                }
            }),
            si_dma_error: self.si_dma_error,
            si_latency: self.si_latency_override.unwrap_or(Cycles::ZERO),
            pif_control_latency: self.pif_control_latency,
            mi_interrupt_occurrences: self.mi_interrupt_occurrences,
            pif_ram: self.pif_ram,
            joybus_frame_configured: self.pif_latch.joybus_frame_configured,
            rsp_dmem: *self.rsp_memory.bank(RspMemoryBank::Dmem),
            rsp_imem: *self.rsp_memory.bank(RspMemoryBank::Imem),
            sp_dma_readback: self.sp_dma_readback,
            sp_pc: self.sp_pc,
            sp_semaphore: self.sp_semaphore,
            active_sp_dma: self.active_sp_dma.map(|pending| PendingSpDmaSnapshot {
                token: pending.token,
                request: pending.request,
            }),
            queued_sp_dma: self.queued_sp_dma,
            sp_dma_setup_cycles: self.sp_dma_setup_cycles,
            vi_registers: self.vi_registers,
            vi_epoch: self.vi_epoch,
            pending_vi_token: self.pending_vi,
            pending_sp_token: self.pending_sp,
            sp_yield_response: self.sp_yield_response,
            sp_full_sync_token: self.sp_full_sync,
            pending_dp_token: self.pending_dp,
            scheduled_events,
            next_event_sequence: self.next_event_sequence,
            next_ai_dma_id: self.next_ai_dma_id,
            save_bytes,
            pending_eeprom_write,
        }
    }

    pub const fn rsp_memory(&self) -> &RspMemory {
        &self.rsp_memory
    }

    /// Mutable access for the one RSP execution engine owned by the host.
    /// Device DMA and the interpreter are never advanced concurrently.
    pub fn rsp_memory_mut(&mut self) -> &mut RspMemory {
        &mut self.rsp_memory
    }

    pub const fn sp_status(&self) -> u32 {
        let mut status = self.sp_status;
        if self.active_sp_dma.is_some() {
            status |= SP_STATUS_DMA_BUSY;
        }
        if self.queued_sp_dma.is_some() {
            status |= SP_STATUS_DMA_FULL;
        }
        status
    }

    pub const fn sp_dma_busy(&self) -> bool {
        self.active_sp_dma.is_some() || self.queued_sp_dma.is_some()
    }

    pub fn set_interrupt_mask(&mut self, source: InterruptSource, enabled: bool) {
        if enabled {
            self.mi_mask |= source.bit();
        } else {
            self.mi_mask &= !source.bit();
        }
    }

    pub fn set_pi_domain_timing(&mut self, domain: PiDomain, timing: PiDomainTiming) {
        match domain {
            PiDomain::Domain1 => self.pi_domain1 = timing,
            PiDomain::Domain2 => self.pi_domain2 = timing,
        }
    }

    pub const fn pi_domain_timing(&self, domain: PiDomain) -> PiDomainTiming {
        match domain {
            PiDomain::Domain1 => self.pi_domain1,
            PiDomain::Domain2 => self.pi_domain2,
        }
    }

    pub fn interrupt_pending(&self, source: InterruptSource) -> bool {
        self.mi_pending & source.bit() != 0
    }

    /// A raw acknowledgement can consume an exact occurrence even while MI masks it.
    pub fn pending_interrupt_occurrence(
        &self,
        source: InterruptSource,
    ) -> Option<InterruptOccurrence> {
        self.mi_interrupt_occurrences[source.index()]
    }

    pub fn raise_interrupt(&mut self, source: InterruptSource) {
        if self.mi_pending & source.bit() == 0 {
            self.mi_pending |= source.bit();
            self.mi_interrupt_occurrences[source.index()] = None;
            self.record(DeviceTraceKind::MiInterruptRaised(source));
        }
    }

    pub(crate) fn raise_or_coalesce_interrupt_occurrence(
        &mut self,
        occurrence: InterruptOccurrence,
    ) -> bool {
        assert_eq!(
            occurrence.at, self.now,
            "interrupt occurrence instant differs from the device commit instant"
        );
        if self.interrupt_pending(occurrence.source) {
            return false;
        }
        self.raise_interrupt_occurrence(occurrence);
        true
    }

    pub fn raise_interrupt_occurrence(&mut self, occurrence: InterruptOccurrence) {
        assert_eq!(
            occurrence.at, self.now,
            "interrupt occurrence instant differs from the device commit instant"
        );
        let source = occurrence.source;
        assert!(
            self.mi_pending & source.bit() == 0,
            "a second exact {source:?} occurrence arrived while its MI level remained pending"
        );
        self.mi_pending |= source.bit();
        self.mi_interrupt_occurrences[source.index()] = Some(occurrence);
        self.record(DeviceTraceKind::MiInterruptRaised(source));
    }

    pub fn clear_interrupt(&mut self, source: InterruptSource) {
        if self.mi_pending & source.bit() != 0 {
            self.mi_pending &= !source.bit();
            self.mi_interrupt_occurrences[source.index()] = None;
            self.record(DeviceTraceKind::MiInterruptCleared(source));
        }
    }

    pub fn cpu_interrupt_pending(&self) -> bool {
        self.mi_pending & self.mi_mask != 0
    }

    /// Seal one currently asserted and enabled MI source for HostKernel.
    /// Masked sources remain visible to raw polling and produce no token.
    pub fn prepare_host_interrupt_service(
        &self,
        source: InterruptSource,
    ) -> Option<PreparedHostInterruptService> {
        (self.mi_pending & self.mi_mask & source.bit() != 0).then_some(
            PreparedHostInterruptService {
                source,
                occurrence: None,
            },
        )
    }

    pub fn prepare_host_interrupt_occurrence_service(
        &self,
        occurrence: InterruptOccurrence,
    ) -> Option<PreparedHostInterruptService> {
        let source = occurrence.source;
        (self.mi_pending & self.mi_mask & source.bit() != 0
            && self.mi_interrupt_occurrences[source.index()] == Some(occurrence))
        .then_some(PreparedHostInterruptService {
            source,
            occurrence: Some(occurrence),
        })
    }

    /// Consume one prepared HostKernel service and acknowledge its MI level.
    ///
    /// Rechecking both predicates rejects a replayed token and prevents a
    /// mask change between prepare and commit from clearing a raw-polled line.
    pub fn commit_host_interrupt_service(
        &mut self,
        prepared: PreparedHostInterruptService,
    ) -> ServicedHostInterrupt {
        let source = prepared.source;
        assert!(
            self.mi_pending & source.bit() != 0,
            "HostKernel interrupt service replayed or lost pending source {source:?}"
        );
        assert!(
            self.mi_mask & source.bit() != 0,
            "HostKernel interrupt service source {source:?} became masked before commit"
        );
        if let Some(occurrence) = prepared.occurrence {
            assert_eq!(
                self.mi_interrupt_occurrences[source.index()],
                Some(occurrence),
                "HostKernel interrupt service occurrence became stale before commit"
            );
        }
        self.clear_interrupt(source);
        ServicedHostInterrupt { source }
    }

    /// A CPU read drains a posted data word before sampling RAM. It cannot
    /// retire a DMA or the terminate-boot handshake (ambiguity 65).
    pub fn drain_pif_word_for_read(&mut self) -> Option<InterruptOccurrence> {
        let Some(PendingSi::PifControl {
            token,
            command: PifControlCommand::WordWrite,
        }) = self.pending_si else {
            return None;
        };
        let key = self.events.keys().find(|(_, seq)| *seq == token).copied()
            .expect("posted PIF word has no completion");
        self.events.remove(&key);
        self.complete_pif_control(token, PifControlCommand::WordWrite)
    }

    pub(crate) fn complete_pif_control(
        &mut self,
        token: u64,
        command: PifControlCommand,
    ) -> Option<InterruptOccurrence> {
        if command == PifControlCommand::TerminateBoot {
            self.pif_ram[63] = 0;
        }
        self.record(DeviceTraceKind::PifControlComplete(command));
        // Release the owner before MI-SI rises, including a coalesced edge.
        self.pending_si = None;
        self.record(DeviceTraceKind::SiBusyCleared);
        let interrupt = InterruptOccurrence {
            source: InterruptSource::Si,
            at: self.now,
            event_sequence: token,
        };
        if !self.raise_or_coalesce_interrupt_occurrence(interrupt) {
            return None;
        }
        self.record(DeviceTraceKind::NotificationReady(
            DeviceNotification::PifControlComplete { command, interrupt },
        ));
        Some(interrupt)
    }

    /// Sample the 64-byte PIF RAM window after draining any posted data word
    /// (`0x1FC007C0..0x1FC00800`). Real hardware exposes PIF RAM to uncached
    /// CPU loads as well as SI DMA; AKI-era hand-rolled joybus code and
    /// boot-handshake polls read it directly (e.g. the terminate-boot status
    /// word at 0x1FC007FC).
    pub fn pif_ram_cpu_read_w(&mut self, offset: usize) -> u32 {
        self.si_word_addr = 0x7c0 | (offset as u16 & 0x3c);
        self.sample_pif_word()
    }

    pub(crate) fn sample_pif_word(&mut self) -> u32 {
        self.si_word_data = match self.si_word_addr & 0x7fc {
            address @ 0x7c0..=0x7fc => {
                let offset = usize::from(address & 0x3c);
                // host-invariant: The mask caps the offset at 60, so all four bytes fit in 64-byte PIF RAM.
                u32::from_be_bytes(self.pif_ram[offset..offset + 4].try_into().unwrap())
            }
            _ => 0, // Boot ROM is locked.
        };
        self.si_word_data
    }

    /// Direct CPU word store into PIF RAM.
    ///
    /// Every word write acquires the same typed SI
    /// owner as DMA and schedules its completion on the device event heap.
    /// Validation and deadline arithmetic precede byte mutation so a rejected
    /// overlap or overflow cannot leave a half-admitted command image.
    pub fn pif_ram_cpu_write_w(&mut self, offset: usize, value: u32) -> Result<(), DeviceFault> {
        self.pif_ram_cpu_write_w_at(offset, value, Cycles::ZERO)
    }

    pub fn pif_ram_cpu_write_w_at(
        &mut self,
        offset: usize,
        value: u32,
        elapsed: Cycles,
    ) -> Result<(), DeviceFault> {
        self.post_pif_word_at(0x7c0 | (offset as u16 & 0x3c), value, elapsed)
    }

    pub(crate) fn post_pif_word_at(
        &mut self,
        address: u16,
        value: u32,
        elapsed: Cycles,
    ) -> Result<(), DeviceFault> {
        let address = address & 0x7fc;
        if self.pending_si.is_some() {
            self.si_dma_error = true;
            return Err(DeviceFault::SiBusy);
        }
        // Only the boot termination strobe belongs to the direct word path.
        let command = if address == 0x7fc && value & 8 != 0 {
            PifControlCommand::TerminateBoot
        } else {
            PifControlCommand::WordWrite
        };
        let start = self
            .now
            .checked_add(elapsed)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let deadline = start
            .checked_add(self.pif_control_latency)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let token = self.next_event_sequence;
        self.next_event_sequence = token.checked_add(1).ok_or(DeviceFault::DeadlineOverflow)?;
        self.si_word_addr = address;
        self.si_word_data = value;
        if address >= 0x7c0 {
            let offset = usize::from(address & 0x3c);
            let stored = if offset == 60 { value & 0xffff_ff08 } else { value };
            self.pif_ram[offset..offset + 4].copy_from_slice(&stored.to_be_bytes());
        }
        self.pending_si = Some(PendingSi::PifControl { token, command });
        self.events.insert((deadline, token), DeviceEvent::PifControl { token });
        self.record(DeviceTraceKind::PifControlStarted(command));
        Ok(())
    }

    /// Exact physical PIF RAM image. Controller Manager getters decode only
    /// this completed device-owned transaction, never a second live sample.
    pub const fn pif_ram(&self) -> &[u8; 64] {
        &self.pif_ram
    }

    pub const fn ai_status(&self) -> u32 {
        let mut status = 0;
        if self.ai_control & 1 != 0 {
            status |= AI_STATUS_ENABLED;
        }
        if self.current_ai.is_some() {
            status |= AI_STATUS_BUSY;
        }
        if self.queued_ai.is_some() {
            status |= AI_STATUS_FULL | 1;
        }
        status
    }

    pub(crate) const fn ai_fifo_full(&self) -> bool {
        self.current_ai.is_some() && self.queued_ai.is_some()
    }

    pub const fn ai_dram_addr(&self) -> RdramAddr {
        self.ai_dram_addr
    }

    /// Pending 8 KiB (`0x2000`) delayed address carry latched when the last
    /// accepted nonzero AI DMA ended on an 8 KiB page boundary
    /// (`(addr + len) & 0x1fff == 0`, ISC `ares/n64/ai/ai.cpp:38-45`).
    pub const fn ai_dma_address_carry(&self) -> bool {
        self.ai_dma_address_carry
    }

    pub const fn ai_control(&self) -> u32 {
        self.ai_control
    }

    pub const fn ai_dacrate(&self) -> u32 {
        self.ai_dacrate
    }

    pub const fn ai_bitrate(&self) -> u32 {
        self.ai_bitrate
    }

    /// True sample rate selected by the latched DAC period and the IPL-owned
    /// television clock. Production may not guess NTSC when boot has not
    /// established that clock authority.
    pub fn ai_sample_period(&self) -> Result<AiSamplePeriod, DeviceFault> {
        let tv_type = self.tv_type.ok_or(DeviceFault::AiClockUnconfigured)?;
        Ok(AiSamplePeriod::new(
            tv_type.vi_clock_hz(),
            self.ai_dacrate + 1,
        ))
    }

    /// Whole-Hz compatibility view of [`Self::ai_sample_period`].
    pub fn ai_sample_rate_hz(&self) -> Result<u32, DeviceFault> {
        Ok(self.ai_sample_period()?.floor_hz())
    }

    /// Guest-visible bytes remaining in the active DMA. The device fabric is
    /// advanced at every translated checkpoint, so this interpolation is a
    /// deterministic function of guest time and never host callback jitter.
    pub fn ai_length(&self) -> u32 {
        let Some(current) = self.current_ai else {
            return 0;
        };
        if let Some(remaining) = current.paused_remaining {
            return remaining;
        }
        if current.request.len == 0 || current.started_at == current.deadline {
            return current.request.len;
        }
        let duration = current.deadline.get() - current.started_at.get();
        let remaining_cycles = current.deadline.get().saturating_sub(self.now.get());
        let tv_type = self
            .tv_type
            .expect("an active AI DMA has an IPL-selected television clock");
        let interval_frames = (u128::from(duration) * u128::from(tv_type.vi_clock_hz()))
            / (u128::from(CPU_CLOCK_HZ) * u128::from(self.ai_dacrate + 1));
        let interval_len = interval_frames * 4;
        let remaining =
            (interval_len * u128::from(remaining_cycles)).div_ceil(u128::from(duration));
        let remaining = remaining.div_ceil(8) * 8;
        u32::try_from(remaining).expect("AI remaining length exceeds u32")
    }

    pub fn stalled_dpc(&self) -> Option<&StalledDpc> {
        self.stalled_dpc.as_ref()
    }

    pub const fn pending_dpc_submission(&self) -> Option<DpcSubmission> {
        match self.pending_dpc {
            Some(pending) => Some(pending.submission),
            None => None,
        }
    }

    pub(crate) fn validate_dpc_range(
        source: DpcSubmissionSource,
        start: u32,
        end: u32,
    ) -> Result<(), DeviceFault> {
        // XBUS wraps inside DMEM. One that wraps onto itself is not modelled
        // (docs/HARDWARE-AMBIGUITY.md, 8).
        let longest = match source {
            DpcSubmissionSource::Rdram => 0x0100_0000,
            DpcSubmissionSource::Dmem => RSP_MEMORY_BANK_SIZE as u32,
        };
        if !start.is_multiple_of(8)
            || !end.is_multiple_of(8)
            || start >= end
            || end > 0x0100_0000
            || end - start > longest
        {
            return Err(DeviceFault::InvalidDpcRange {
                submission_source: source,
                start,
                end,
            });
        }
        Ok(())
    }

    pub(crate) fn begin_dpc_submission(
        &mut self,
        source: DpcSubmissionSource,
        start: u32,
        end: u32,
        rollback: DpcRegisters,
    ) -> Result<DpcSubmission, DeviceFault> {
        if self.pending_dpc.is_some() {
            return Err(DeviceFault::DpBusy);
        }
        Self::validate_dpc_range(source, start, end)?;
        let token = self.next_event_sequence;
        self.next_event_sequence = self
            .next_event_sequence
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let submission = DpcSubmission {
            token,
            source,
            start,
            end,
        };
        self.install_dpc_submission(submission, rollback);
        Ok(submission)
    }

    /// START_VALID is the caller's: only an END or a typed range uses it up.
    fn install_dpc_submission(&mut self, submission: DpcSubmission, rollback: DpcRegisters) {
        self.dpc.status |= DPC_STATUS_END_VALID | DPC_STATUS_DMA_BUSY | DPC_STATUS_CMD_BUSY;
        self.pending_dpc = Some(PendingDpc {
            submission,
            rollback,
            dma_completed_early: false,
            tail_flushed: false,
        });
    }

    /// Reserve exact, monotonically ordered tokens for an RSP task's DPC
    /// runs without exposing any pending transaction or mutating DPC
    /// registers. All ranges are validated and ordinal capacity is proven
    /// before `next_event_sequence` advances.
    pub fn reserve_dpc_submission_batch(
        &mut self,
        requests: &[(DpcSubmissionSource, u32, u32)],
    ) -> Result<ReservedDpcSubmissionBatch, DeviceFault> {
        let requests: Vec<_> = requests
            .iter()
            .map(|&(source, start, end)| (source, start, end, 1u64))
            .collect();
        self.reserve_dpc_submission_batch_with_temporal_spans(&requests)
    }

    /// The temporal-span form used when a capture binds additional ordered
    /// observations after a member's DPC token. `span` includes the DPC token
    /// itself, so the following member is guaranteed to sort after every
    /// boundary reserved within the preceding member's span.
    pub fn reserve_dpc_submission_batch_with_temporal_spans(
        &mut self,
        requests: &[(DpcSubmissionSource, u32, u32, u64)],
    ) -> Result<ReservedDpcSubmissionBatch, DeviceFault> {
        if self.pending_dpc.is_some() {
            return Err(DeviceFault::DpBusy);
        }
        for &(source, start, end, span) in requests {
            Self::validate_dpc_range(source, start, end)?;
            assert!(span != 0, "a reserved DPC temporal span cannot be zero");
        }
        let first = self.next_event_sequence;
        let total_span = requests
            .iter()
            .try_fold(0u64, |total, request| total.checked_add(request.3))
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let next = first
            .checked_add(total_span)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let mut cursor = first;
        let submissions = requests
            .iter()
            .map(|&(source, start, end, span)| {
                let submission = DpcSubmission {
                    token: cursor,
                    source,
                    start,
                    end,
                };
                cursor = cursor
                    .checked_add(span)
                    .expect("the temporal-span sum was preflighted below");
                submission
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        self.next_event_sequence = next;
        Ok(ReservedDpcSubmissionBatch {
            submissions,
            next: 0,
        })
    }

    pub(crate) fn discard_flushed_dpc(&mut self) -> bool {
        if self.dpc.status & DPC_STATUS_FLUSH == 0 {
            return false;
        }
        self.dpc.current = self.dpc.end;
        self.abandon_stalled_dpc();
        true
    }

    /// Activate the next member of one ordered reservation through the same
    /// architectural register transition as [`Self::request_dpc_submission`].
    /// The reservation advances only after every fallible admission check.
    pub fn activate_reserved_dpc_submission(
        &mut self,
        batch: &mut ReservedDpcSubmissionBatch,
    ) -> Result<Option<DpcSubmission>, DeviceFault> {
        if self.pending_dpc.is_some() {
            return Err(DeviceFault::DpBusy);
        }
        let submission = *batch
            .submissions
            .get(batch.next)
            .expect("reserved DPC submission batch is exhausted");
        Self::validate_dpc_range(submission.source, submission.start, submission.end)?;
        let rollback = self.dpc;
        self.dpc.start = submission.start;
        self.dpc.end = submission.end;
        self.dpc.current = submission.start;
        match submission.source {
            DpcSubmissionSource::Rdram => self.dpc.status &= !DPC_STATUS_XBUS_DMEM_DMA,
            DpcSubmissionSource::Dmem => self.dpc.status |= DPC_STATUS_XBUS_DMEM_DMA,
        }
        self.dpc.status &= !DPC_STATUS_START_VALID;
        batch.next += 1;
        if self.discard_flushed_dpc() {
            return Ok(None);
        }
        if self.dpc.status & DPC_STATUS_FREEZE != 0 {
            self.abandon_stalled_dpc();
            return Ok(None);
        }
        self.install_dpc_submission(submission, rollback);
        Ok(Some(submission))
    }

    /// Begin one renderer transaction through the same state used by raw
    /// START/END MMIO. The range is not architecturally consumed until the
    /// renderer returns and the caller commits this exact token.
    pub fn request_dpc_submission(
        &mut self,
        source: DpcSubmissionSource,
        start: u32,
        end: u32,
    ) -> Result<Option<DpcSubmission>, DeviceFault> {
        if self.pending_dpc.is_some() {
            return Err(DeviceFault::DpBusy);
        }
        Self::validate_dpc_range(source, start, end)?;
        let rollback = self.dpc;
        self.dpc.start = start;
        self.dpc.end = end;
        self.dpc.current = start;
        match source {
            DpcSubmissionSource::Rdram => self.dpc.status &= !DPC_STATUS_XBUS_DMEM_DMA,
            DpcSubmissionSource::Dmem => self.dpc.status |= DPC_STATUS_XBUS_DMEM_DMA,
        }
        self.dpc.status &= !DPC_STATUS_START_VALID;
        if self.discard_flushed_dpc() {
            return Ok(None);
        }
        if self.dpc.status & DPC_STATUS_FREEZE != 0 {
            // The range latched here opens its own stream, so CLR_FREEZE must
            // resume at `start`. Without FREEZE the commit drops the tail.
            self.abandon_stalled_dpc();
            return Ok(None);
        }
        self.begin_dpc_submission(source, start, end, rollback)
            .map(Some)
    }

    /// Shorten an admitted range to the complete commands before
    /// `command_start`, where a cut command begins.
    ///
    /// The DP executes each command as it arrives, so the commands before a
    /// cut one are not held back with it. The caller renders and commits the
    /// returned range, then admits the rest with
    /// [`Self::readmit_cut_dpc_command`] and parks it.
    pub fn shorten_dpc_submission(
        &mut self,
        token: u64,
        command_start: u32,
    ) -> Result<DpcSubmission, DeviceFault> {
        let pending = self
            .pending_dpc
            .as_mut()
            .ok_or(DeviceFault::NoPendingDpcSubmission)?;
        let submission = pending.submission;
        if submission.token != token {
            return Err(DeviceFault::StaleDpcSubmission {
                pending_token: submission.token,
                received_token: token,
            });
        }
        assert!(
            command_start < submission.end,
            "cut DPC command start lies outside the admitted range"
        );
        Self::validate_dpc_range(submission.source, submission.start, command_start)?;
        pending.submission.end = command_start;
        self.dpc.end = command_start;
        Ok(pending.submission)
    }

    /// Admit the cut command left after a shortened range committed: the
    /// bytes from CURRENT to the END the guest wrote.
    pub fn readmit_cut_dpc_command(
        &mut self,
        source: DpcSubmissionSource,
        end: u32,
    ) -> Result<DpcSubmission, DeviceFault> {
        let rollback = self.dpc;
        let submission = self.begin_dpc_submission(source, rollback.current, end, rollback)?;
        self.dpc.end = end;
        Ok(submission)
    }

    /// Consume an admitted token by PARKING its incomplete tail.
    ///
    /// Every fallible check precedes mutation, so a rejected park leaves the
    /// transaction exactly as it was. On success the token is consumed once,
    /// CURRENT identifies the stalled command, and the DP stays busy without
    /// a live renderer transaction.
    pub fn park_dpc_submission(
        &mut self,
        token: u64,
        command_start: u32,
        exposed_end: u32,
        bytes_required: u32,
        retained_words: Vec<u32>,
    ) -> Result<(), DeviceFault> {
        let pending = self
            .pending_dpc
            .ok_or(DeviceFault::NoPendingDpcSubmission)?;
        if pending.submission.token != token {
            return Err(DeviceFault::StaleDpcSubmission {
                pending_token: pending.submission.token,
                received_token: token,
            });
        }
        assert_eq!(
            pending.submission.end, exposed_end,
            "parked DPC END disagrees with the admitted transaction"
        );
        assert!(
            command_start >= pending.submission.start && command_start < exposed_end,
            "parked command start lies outside the admitted DPC range"
        );
        let retained_bytes = u32::try_from(retained_words.len() * size_of::<u32>())
            .expect("parked DPC tail exceeds u32");
        assert_eq!(
            command_start.checked_add(retained_bytes),
            Some(exposed_end),
            "parked words do not exactly cover command_start..exposed_end"
        );
        assert!(
            retained_bytes < bytes_required,
            "parked DPC command is not incomplete"
        );
        if pending.tail_flushed {
            self.dpc.current = exposed_end;
            self.dpc.status &= !(DPC_STATUS_END_VALID | DPC_STATUS_DMA_BUSY | DPC_STATUS_CMD_BUSY);
            self.pending_dpc = None;
            return Ok(());
        }
        self.dpc.current = command_start;
        self.dpc.end = exposed_end;
        self.stalled_dpc = Some(StalledDpc {
            source: pending.submission.source,
            command_start,
            exposed_end,
            bytes_required,
            retained_words,
        });
        self.pending_dpc = None;
        Ok(())
    }

    /// Commit renderer acceptance. CURRENT advances only here, after the
    /// selected backend has consumed the submitted bytes.
    pub fn commit_dpc_submission(&mut self, token: u64) -> Result<(), DeviceFault> {
        let pending = self
            .pending_dpc
            .ok_or(DeviceFault::NoPendingDpcSubmission)?;
        if pending.submission.token != token {
            return Err(DeviceFault::StaleDpcSubmission {
                pending_token: pending.submission.token,
                received_token: token,
            });
        }
        self.dpc.commit_range(pending.submission.end);
        // A completed dispatch consumed any tail it was resuming.
        self.stalled_dpc = None;
        self.pending_dpc = None;
        Ok(())
    }

    /// Complete the command-fetch DMA once a raw-DPC worker owns immutable
    /// inputs. The terminal commit still owns END_VALID and CMD_BUSY.
    ///
    /// Command DMA advances CURRENT to END as it ingests the range (*RSP
    /// Programmer's Guide*, "RDP command buffer operation", p. 100), so a
    /// finished fetch publishes CURRENT == END. Leaving CURRENT at START would
    /// expose DMA idle with nothing ingested.
    pub fn complete_dpc_dma_after_worker_handoff(&mut self, token: u64) -> Result<(), DeviceFault> {
        let pending = self
            .pending_dpc
            .as_mut()
            .ok_or(DeviceFault::NoPendingDpcSubmission)?;
        if pending.submission.token != token {
            return Err(DeviceFault::StaleDpcSubmission {
                pending_token: pending.submission.token,
                received_token: token,
            });
        }
        pending.dma_completed_early = true;
        self.dpc.current = pending.submission.end;
        self.dpc.status &= !DPC_STATUS_DMA_BUSY;
        Ok(())
    }

    /// Roll back every register mutation made while accepting a renderer
    /// transaction. This closes the interleaving where a backend rejection
    /// could otherwise consume START_VALID or advance a range that never ran.
    pub fn cancel_dpc_submission(&mut self, token: u64) -> Result<(), DeviceFault> {
        let pending = self
            .pending_dpc
            .ok_or(DeviceFault::NoPendingDpcSubmission)?;
        if pending.submission.token != token {
            return Err(DeviceFault::StaleDpcSubmission {
                pending_token: pending.submission.token,
                received_token: token,
            });
        }
        // A handed-off batch owns a scheduled retirement; rolling its
        // registers back underneath that event would let the deadline retire
        // a batch that never ran. Cancel the retirement ticket first.
        if self.outstanding_dpc_retirement().is_some() {
            return Err(DeviceFault::DpcRetirementOutstanding);
        }
        // Reverse only the admission-owned registers. The four performance
        // counters and any counter-clear issued during admission are NOT rolled
        // back: a wholesale `self.dpc = pending.rollback` would resurrect a
        // cleared counter, and mode-command interleaving is preserved by the
        // rollback.status mirror maintained in the STATUS write handler.
        self.dpc.start = pending.rollback.start;
        self.dpc.end = pending.rollback.end;
        self.dpc.current = pending.rollback.current;
        self.dpc.status = pending.rollback.status;
        self.pending_dpc = None;
        Ok(())
    }

    /// The one unredeemed handed-off batch retirement, if any.
    pub fn outstanding_dpc_retirement(&self) -> Option<PendingDpcRetirement> {
        self.pending_dpc_retirements
            .back()
            .copied()
            .filter(|retirement| !retirement.redeemed)
    }

    /// Every scheduled batch retirement, oldest first.
    pub fn pending_dpc_retirements(&self) -> impl Iterator<Item = PendingDpcRetirement> + '_ {
        self.pending_dpc_retirements.iter().copied()
    }

    /// Atomically hand the active first member of a raw-DPC batch to an
    /// asynchronous renderer and schedule the batch's retirement.
    ///
    /// Command DMA has ingested the immutable range once the renderer owns
    /// it, so DMA_BUSY clears and CURRENT advances to END (*RSP Programmer's
    /// Guide*, "RDP command buffer operation", p. 100); END_VALID and
    /// CMD_BUSY stay set until the member's terminal commit. The retirement
    /// fires at `now + latency`, a deterministic emulated instant chosen by
    /// the caller's workload policy. A `FullSync` batch reserves the sole DP
    /// completion slot now, so no other FullSync can be scheduled ahead of it.
    ///
    /// A redeemed predecessor still awaiting its own deadline may hold the DP
    /// slot; the new retirement queues behind it and inherits the slot when
    /// the predecessor fires. Every check precedes mutation.
    pub fn hand_off_dpc_batch(
        &mut self,
        first_token: u64,
        latency: Cycles,
        completion: DpcRetirementCompletion,
    ) -> Result<DpcRetirementTicket, DeviceFault> {
        self.hand_off_dpc_batch_with_publications(first_token, latency, completion, &[])
    }

    /// Hand off a raw-DPC batch with optional strictly-increasing early
    /// target-run publication latencies (`0 < pub_latency < latency`).
    ///
    /// Each early publication schedules a `DeviceEvent::DpcPublish` ordered
    /// ahead of the batch's `DpcRetire` event (and ahead of any device event
    /// started later at the same cycle). All early publications must be
    /// redeemed at their deadlines (or cleared by `pull_in_dpc_retirement` /
    /// `cancel_dpc_retirement`) before time advances past them.
    pub fn hand_off_dpc_batch_with_publications(
        &mut self,
        first_token: u64,
        latency: Cycles,
        completion: DpcRetirementCompletion,
        publication_latencies: &[Cycles],
    ) -> Result<DpcRetirementTicket, DeviceFault> {
        assert!(
            latency.get() > 0,
            "a DPC retirement latency must be nonzero"
        );
        let pending = self
            .pending_dpc
            .ok_or(DeviceFault::NoPendingDpcSubmission)?;
        if pending.submission.token != first_token {
            return Err(DeviceFault::StaleDpcSubmission {
                pending_token: pending.submission.token,
                received_token: first_token,
            });
        }
        if self.outstanding_dpc_retirement().is_some() {
            return Err(DeviceFault::DpcRetirementOutstanding);
        }
        let deadline = self
            .now
            .checked_add(latency)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        if self
            .pending_dpc_retirements
            .back()
            .is_some_and(|previous| previous.deadline > deadline)
        {
            return Err(DeviceFault::DpcRetirementOutstanding);
        }
        let mut pub_deadlines = Vec::with_capacity(publication_latencies.len());
        let mut prev_latency: Option<Cycles> = None;
        for &pub_latency in publication_latencies {
            assert!(
                pub_latency.get() > 0 && pub_latency < latency,
                "early DPC publication latency {pub_latency:?} must satisfy 0 < lat < {latency:?}"
            );
            if let Some(prev) = prev_latency {
                assert!(
                    pub_latency > prev,
                    "early DPC publication latencies must be strictly increasing ({prev:?} -> {pub_latency:?})"
                );
            }
            prev_latency = Some(pub_latency);
            let pub_deadline = self
                .now
                .checked_add(pub_latency)
                .ok_or(DeviceFault::DeadlineOverflow)?;
            pub_deadlines.push(pub_deadline);
        }
        let needed_tokens = u64::try_from(pub_deadlines.len())
            .ok()
            .and_then(|count| count.checked_add(1))
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let first_seq = self.next_event_sequence;
        let next_event_sequence = first_seq
            .checked_add(needed_tokens)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let token = first_seq + u64::try_from(pub_deadlines.len()).expect("len fits u64");
        let reserve_dp = match (completion, self.pending_dp) {
            (DpcRetirementCompletion::NoInterrupt, _) => false,
            (DpcRetirementCompletion::FullSync, None) => true,
            (DpcRetirementCompletion::FullSync, Some(owner))
                if self.pending_dpc_retirements.iter().any(|queued| {
                    queued.token == owner && queued.completion == DpcRetirementCompletion::FullSync
                }) =>
            {
                false
            }
            (DpcRetirementCompletion::FullSync, Some(_)) => return Err(DeviceFault::DpBusy),
        };

        self.next_event_sequence = next_event_sequence;
        let active = self
            .pending_dpc
            .as_mut()
            .expect("pending DPC submission was checked above");
        active.dma_completed_early = true;
        self.dpc.current = active.submission.end;
        self.dpc.status &= !DPC_STATUS_DMA_BUSY;
        if reserve_dp {
            self.pending_dp = Some(token);
        }
        for (index, pub_deadline) in pub_deadlines.into_iter().enumerate() {
            let run = u32::try_from(index).expect("early DPC publication index fits u32");
            let event_token = first_seq + u64::from(run);
            self.pending_dpc_publications
                .push_back(PendingDpcPublication {
                    retirement_token: token,
                    event_token,
                    run,
                    deadline: pub_deadline,
                    redeemed: false,
                });
            self.events.insert(
                (pub_deadline, event_token),
                DeviceEvent::DpcPublish {
                    token: event_token,
                    run,
                },
            );
        }
        self.pending_dpc_retirements
            .push_back(PendingDpcRetirement {
                token,
                deadline,
                completion,
                redeemed: false,
            });
        self.events
            .insert((deadline, token), DeviceEvent::DpcRetire { token });
        Ok(DpcRetirementTicket {
            token,
            deadline,
            completion,
        })
    }

    /// Record that the host wrote early target-run `run`'s bytes to RDRAM at
    /// its scheduled publication deadline.
    pub fn redeem_dpc_publication(
        &mut self,
        ticket: &DpcRetirementTicket,
        run: u32,
    ) -> Result<(), DeviceFault> {
        let _ = self.dpc_retirement_index(ticket)?;
        let entry = self
            .pending_dpc_publications
            .iter_mut()
            .find(|entry| entry.retirement_token == ticket.token && !entry.redeemed)
            .ok_or(DeviceFault::UnknownDpcRetirement {
                token: ticket.token,
            })?;
        assert_eq!(
            entry.run, run,
            "early DPC publications must be redeemed in run order (expected {}, got {run})",
            entry.run
        );
        entry.redeemed = true;
        Ok(())
    }

    fn remove_unredeemed_dpc_publications(&mut self, retirement_token: u64) {
        self.pending_dpc_publications.retain(|entry| {
            if entry.retirement_token == retirement_token && !entry.redeemed {
                let removed = self.events.remove(&(entry.deadline, entry.event_token));
                assert!(
                    removed.is_some(),
                    "an unredeemed DPC publication owns its scheduled event"
                );
                false
            } else {
                true
            }
        });
    }

    /// Record that the host joined the renderer and committed every batch
    /// member, so the scheduled retirement may fire at its deadline.
    pub fn redeem_dpc_retirement(
        &mut self,
        ticket: DpcRetirementTicket,
    ) -> Result<(), DeviceFault> {
        let index = self.dpc_retirement_index(&ticket)?;
        if self.pending_dpc.is_some() {
            return Err(DeviceFault::DpcRetirementMembersUncommitted);
        }
        assert!(
            !self
                .pending_dpc_publications
                .iter()
                .any(|entry| entry.retirement_token == ticket.token && !entry.redeemed),
            "cannot redeem DPC retirement {} while early publications remain unredeemed",
            ticket.token
        );
        self.pending_dpc_retirements[index].redeemed = true;
        Ok(())
    }

    /// A dependency join has already committed the remaining target bytes.
    /// Cancel only their publications, preserving the original FullSync edge.
    pub fn finish_dpc_publications(
        &mut self,
        ticket: &DpcRetirementTicket,
    ) -> Result<(), DeviceFault> {
        self.dpc_retirement_index(ticket)?;
        self.remove_unredeemed_dpc_publications(ticket.token);
        Ok(())
    }

    /// Move an outstanding retirement to the next cycle when that is earlier
    /// than its scheduled deadline, never ahead of a queued predecessor.
    /// Used when a later graphics task forces the join before the deadline.
    pub fn pull_in_dpc_retirement(
        &mut self,
        ticket: &mut DpcRetirementTicket,
    ) -> Result<crate::EmulatedInstant, DeviceFault> {
        let index = self.dpc_retirement_index(ticket)?;
        self.remove_unredeemed_dpc_publications(ticket.token);
        let next_cycle = self
            .now
            .checked_add(Cycles::new(1))
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let floor = index
            .checked_sub(1)
            .map(|previous| self.pending_dpc_retirements[previous].deadline)
            .map_or(next_cycle, |previous| previous.max(next_cycle));
        let retirement = &mut self.pending_dpc_retirements[index];
        if floor < retirement.deadline {
            crate::rcp_trace::record(crate::rcp_trace::Event::Pull {
                token: retirement.token,
                old: retirement.deadline.get(),
                new: floor.get(),
            });
            let event = self
                .events
                .remove(&(retirement.deadline, retirement.token))
                .expect("a scheduled DPC retirement owns its event");
            self.events.insert((floor, retirement.token), event);
            retirement.deadline = floor;
            ticket.deadline = floor;
        }
        Ok(ticket.deadline)
    }

    /// Withdraw an unredeemed retirement (renderer rejection). The handed-off
    /// member transaction is then rolled back with
    /// [`Self::cancel_dpc_submission`], which restores CURRENT and DMA_BUSY.
    pub fn cancel_dpc_retirement(
        &mut self,
        ticket: DpcRetirementTicket,
    ) -> Result<(), DeviceFault> {
        let index = self.dpc_retirement_index(&ticket)?;
        self.remove_unredeemed_dpc_publications(ticket.token);
        let retirement = self
            .pending_dpc_retirements
            .remove(index)
            .expect("indexed DPC retirement exists");
        self.events
            .remove(&(retirement.deadline, retirement.token))
            .expect("a scheduled DPC retirement owns its event");
        if self.pending_dp == Some(retirement.token) {
            self.pending_dp = None;
        }
        Ok(())
    }

    fn dpc_retirement_index(&self, ticket: &DpcRetirementTicket) -> Result<usize, DeviceFault> {
        let index = self
            .pending_dpc_retirements
            .iter()
            .position(|retirement| retirement.token == ticket.token)
            .ok_or(DeviceFault::UnknownDpcRetirement {
                token: ticket.token,
            })?;
        assert!(
            !self.pending_dpc_retirements[index].redeemed,
            "a live DPC retirement ticket names an already redeemed retirement"
        );
        Ok(index)
    }

    pub const fn si_status(&self) -> u32 {
        let mut status = 0;
        match self.pending_si {
            Some(PendingSi::Dma { .. }) => status |= 1,
            Some(PendingSi::PifControl { .. }) => status |= 1 | 2,
            None => {}
        }
        if self.si_dma_error {
            status |= 1 << 3;
        }
        if self.mi_pending & InterruptSource::Si.bit() != 0 {
            status |= 1 << 12;
        }
        status
    }

    /// Current VI field selected by `VI_CURRENT` bit zero. Public `rcp.h` and
    /// the `osViGetCurrentField` manual define it as zero in non-interlaced
    /// mode and alternating zero/one for interlaced fields.
    pub fn vi_field(&self) -> u32 {
        let total = self.vi_registers[6];
        if total == 0 || total & 1 != 0 {
            return 0;
        }
        self.vi_field_interval.map_or(0, |interval| {
            let elapsed = self
                .now
                .checked_duration_since(self.vi_epoch)
                .expect("VI epoch cannot follow the device clock");
            ((elapsed.get() / interval.get()) & 1) as u32
        })
    }

    pub const fn tv_type(&self) -> Option<TvType> {
        self.tv_type
    }

    pub const fn vi_field_interval(&self) -> Option<Cycles> {
        self.vi_field_interval
    }

    /// Current sampled VI half-line. The public VI manual defines V_CURRENT
    /// as an even sequence `0,2,...` in non-interlaced mode and alternating
    /// even/odd sequences in interlaced mode. The caller-supplied field
    /// interval supplies the deterministic time base while VI_V_SYNC supplies
    /// the field size. Before either is configured the hardware-facing value
    /// remains zero.
    pub fn vi_current(&self) -> u32 {
        let Some(interval) = self.vi_field_interval else {
            return 0;
        };
        let total = self.vi_registers[6] & 0x3ff;
        if total == 0 {
            return 0;
        }
        let elapsed = self
            .now
            .checked_duration_since(self.vi_epoch)
            .expect("VI epoch cannot follow the device clock")
            .get();
        let phase = elapsed % interval.get();
        let field = self.vi_field();
        let lines_in_field = (total + 2 - field) / 2;
        let line = u32::try_from(
            (u128::from(phase) * u128::from(lines_in_field)) / u128::from(interval.get()),
        )
        .expect("VI line exceeds u32");
        line * 2 + field
    }

    /// The framebuffer line width in pixels, latched from `OSViMode.common.width`
    /// into VI_WIDTH (`vi_registers[2]`, a 12-bit field). `None` before the
    /// first `osViSetMode` (no mode latched), so a presenter can fall back to a
    /// default rather than a bogus zero-stride. This is the origin's line
    /// stride the CPU/RSP write into — the correct stride for reading the
    /// framebuffer, as distinct from the displayed x-scale.
    pub fn vi_width(&self) -> Option<u32> {
        let width = self.vi_registers[2] & 0x0fff;
        (width != 0).then_some(width)
    }

    /// The live VI_STATUS/VI_CONTROL register (`vi_registers[0]`), read as a
    /// direct field access. This is the cheap presenter path: it is the same
    /// value `read_live_device_mmio(0xA440_0000)` returns, but without the
    /// per-call MMIO address-decode the raw read routes through -- which a
    /// host presenter must not pay once per presented frame.
    pub fn vi_control(&self) -> u32 {
        self.vi_registers[0]
    }

    /// The guest-programmed active digital output height in lines, decoded
    /// from VI_V_START (`vi_registers[10]`) exactly as
    /// `fn64_render::ViActiveWindow` decodes it: the half-line interval
    /// `(end - start) / 2`. `None` until both the H and V intervals have been
    /// programmed, since register initialization is not atomic, and `None`
    /// for an empty or reversed window (an inactive image).
    ///
    /// A presenter must size its surface from this rather than from a fixed
    /// 240: the guest's own output rectangle is the only authority for how
    /// many scanned-out lines exist, and rows past it are memory the game
    /// never rendered into. Measured on WM2000, V_START is `0x002501ff` --
    /// half-lines 37..511, i.e. **237** output lines, not 240.
    pub fn vi_output_height(&self) -> Option<u32> {
        let horizontal = self.vi_registers[9];
        let vertical = self.vi_registers[10];
        let used = 0x03ff | (0x03ff << 16);
        if horizontal & used == 0 || vertical & used == 0 {
            return None;
        }
        let (h_start, h_end) = ((horizontal >> 16) & 0x03ff, horizontal & 0x03ff);
        let start = (vertical >> 16) & 0x03ff;
        let end = vertical & 0x03ff;
        (h_end > h_start && end >= start + 2).then(|| (end - start) / 2)
    }

    /// The physical RDRAM address the video interface is currently scanning
    /// out, read straight from VI_ORIGIN (`vi_registers[1]`, masked to 24 bits
    /// on write). `None` while the register is still zero, so a presenter can
    /// tell "no scanout programmed yet" from "scanning out address 0".
    ///
    /// This is the ONLY origin fact that holds for every game, because it is
    /// the register the hardware actually scans from. `osViSwapBuffer` is one
    /// way to reach it, not the only one: libultra's VI manager latches the
    /// swapped pointer into this register at the next retrace, but a game may
    /// equally program VI_ORIGIN itself and never call the libultra entry
    /// point at all. WM2000 is exactly that second shape -- it alternates two
    /// framebuffers (`0x0038fbc0`/`0x003c7fc0`) by writing VI_ORIGIN through
    /// raw MMIO, so `Executor::vi().current_framebuffer` (which only
    /// `osViSwapBuffer_recomp` ever sets) stays `None` forever while the game
    /// is in fact double-buffering normally. A presenter keyed on the libultra
    /// call therefore shows nothing for such a game even though every frame
    /// was rendered; keyed on this register it shows the same pixels the
    /// hardware would.
    pub fn vi_origin(&self) -> Option<u32> {
        let origin = self.vi_registers[1];
        (origin != 0).then_some(origin)
    }

    /// Install an explicit field-duration override for compatibility tests or
    /// embedders without IPL state. This clears the typed television standard;
    /// production boot should call [`Self::configure_tv_type`] instead.
    pub fn arm_vi(&mut self, interval: Cycles) -> Result<(), DeviceFault> {
        if interval.get() == 0 {
            return Err(DeviceFault::ZeroViInterval);
        }
        self.tv_type = None;
        self.vi_field_interval = Some(interval);
        self.vi_epoch = self.now;
        self.reschedule_vi_interrupt()
    }

    /// Select the IPL television standard used to interpret VI and AI timing.
    /// The beam needs a nonzero control type and H_SYNC/V_SYNC. TV
    /// type is boot metadata, while those registers are the hardware mode.
    pub fn configure_tv_type(&mut self, tv_type: TvType) -> Result<Option<Cycles>, DeviceFault> {
        self.tv_type = Some(tv_type);
        self.vi_epoch = self.now;
        self.refresh_vi_interval_from_standard()?;
        Ok(self.vi_field_interval)
    }

    pub(crate) fn refresh_vi_interval_from_standard(&mut self) -> Result<(), DeviceFault> {
        let Some(tv_type) = self.tv_type else {
            return self.reschedule_vi_interrupt();
        };
        let interval = tv_type.programmed_field_cycles(self.vi_registers[7], self.vi_registers[6]);
        // IPL can program sync well before the guest enables scanout (#1134).
        // A stopped beam has neither a field phase nor a future interrupt.
        let Some(interval) = interval.filter(|_| self.vi_control() & 3 != 0) else {
            self.vi_field_interval = None;
            if let Some(stale_token) = self.pending_vi.take() {
                self.events.retain(
                    |_, event| !matches!(event, DeviceEvent::Vi { token } if *token == stale_token),
                );
            }
            return Ok(());
        };
        if self.vi_field_interval.is_none() {
            self.vi_epoch = self.now;
        }
        self.vi_field_interval = Some(Cycles::new(interval));
        // Timing-register writes alter the running VI cadence; they do not
        // restart the beam at scanline zero. Keeping the IPL/configuration
        // epoch prevents a VI manager that rewrites its mode every retrace
        // from scheduling VI_INTR again a few scanlines after acknowledgement.
        self.reschedule_vi_interrupt()
    }

    pub(crate) fn reschedule_vi_interrupt(&mut self) -> Result<(), DeviceFault> {
        let Some(interval) = self.vi_field_interval else {
            return Ok(());
        };
        if let Some(stale) = self.pending_vi.take() {
            self.events
                .retain(|_, event| !matches!(event, DeviceEvent::Vi { token } if *token == stale));
        }
        let total = self.vi_registers[6];
        let target = self.vi_registers[3];
        if total != 0 && target > total {
            return Ok(());
        }
        let period = u128::from(interval.get());
        let epoch = u128::from(self.vi_epoch.get());
        let now = u128::from(self.now.get());
        let current = (now - epoch) / period;
        // VI_V_TOTAL is a terminal count. In an odd field an even
        // comparator fires one line early, including across the boundary
        // for target zero (N64brew VI_V_INTR).
        let interlaced = total != 0 && total & 1 == 0;
        let mut deadline = u128::MAX;
        for index in current..=current + 2 {
            let field = u32::from(interlaced && index & 1 != 0);
            let lines = (total + 2 - field) / 2;
            let base = epoch + index * period;
            let line = if total == 0 { 0 } else { target / 2 };
            let offset = |line: u32| (period * u128::from(line)).div_ceil(u128::from(lines));
            if interlaced && target == 0 && field == 0 {
                let last = base + offset(lines - 1);
                if last > now {
                    deadline = deadline.min(last);
                }
            }
            let early = field == 1 && target & 1 == 0;
            let Some(line) = line.checked_sub(u32::from(early)) else {
                continue;
            };
            let at = base + offset(line);
            if at > now {
                deadline = deadline.min(at);
            }
        }
        let deadline = u64::try_from(deadline).map_err(|_| DeviceFault::DeadlineOverflow)?;
        let token = self.next_event_sequence;
        self.next_event_sequence = self
            .next_event_sequence
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        self.pending_vi = Some(token);
        self.events.insert(
            (crate::EmulatedInstant::new(deadline), token),
            DeviceEvent::Vi { token },
        );
        Ok(())
    }

    /// Install an explicit fixed SI DMA completion latency, overriding the
    /// hardware Joybus wire-timing model (primarily for deterministic unit and
    /// shared-deadline netplay tests).
    pub fn set_si_latency(&mut self, latency: Cycles) {
        assert!(latency.get() > 0, "SI latency must be nonzero");
        self.si_latency_override = Some(latency);
    }

    /// Restore the default hardware Joybus SI DMA timing model after a
    /// [`Self::set_si_latency`] override.
    pub fn clear_si_latency_override(&mut self) {
        self.si_latency_override = None;
    }

    /// Explicit SI DMA latency override if installed, or `None` when the
    /// hardware Joybus timing model is active.
    pub const fn si_latency_override(&self) -> Option<Cycles> {
        self.si_latency_override
    }

    fn effective_si_latency(
        &self,
        kind: SiDmaKind,
        pif_ram: &[u8; 64],
        pif_latch: PifDmaLatch,
    ) -> Cycles {
        self.si_latency_override
            .unwrap_or_else(|| si_timing::si_dma_hardware_latency(kind, pif_ram, pif_latch))
    }

    pub fn set_pif_control_latency(&mut self, latency: Cycles) {
        assert!(latency.get() > 0, "PIF control latency must be nonzero");
        self.pif_control_latency = latency;
    }

    pub fn next_deadline(&self) -> Option<crate::EmulatedInstant> {
        self.events.first_key_value().map(|(key, _)| key.0)
    }

    /// What a CPU polling `SP_STATUS` for HALT -- the first step of the
    /// public `osSpTaskLoad` sequence -- is waiting on. Task admission
    /// requires both the HALT bit and no in-flight completion token.
    pub fn sp_halt_wait(&self) -> SpHaltWait {
        let Some(token) = self.pending_sp else {
            return if self.sp_status & SP_STATUS_HALT != 0 {
                SpHaltWait::Halted
            } else {
                SpHaltWait::NoTaskInFlight {
                    status: self.sp_status(),
                }
            };
        };
        self.events
            .iter()
            .find(|(_, event)| event.stops_sp_task(token))
            .map_or(SpHaltWait::RunningUnscheduled, |(&(at, _), _)| {
                SpHaltWait::CompletesAt(at)
            })
    }

    /// Exact pending VI interrupt deadline. Hosts use this rather than adding
    /// a cached interval to an older host tick: instruction checkpoints may
    /// advance the shared clock between quiescent field pumps, and VI timing
    /// register writes may reschedule the next interrupt.
    pub fn next_vi_deadline(&self) -> Option<crate::EmulatedInstant> {
        let pending = self.pending_vi?;
        self.events
            .iter()
            .find_map(|(&(at, _), event)| match event {
                DeviceEvent::Vi { token } if *token == pending => Some(at),
                _ => None,
            })
    }

    pub fn trace(&self) -> &[DeviceTraceEvent] {
        &self.trace
    }

    pub const fn trace_summary(&self) -> DeviceTraceSummary {
        self.trace_summary
    }

    /// Control diagnostic event retention without changing device behavior or
    /// the constant-space transition summary. Disabling also releases events
    /// already retained by the current exploratory run.
    pub fn set_trace_enabled(&mut self, enabled: bool) {
        self.trace_enabled = enabled;
        if !enabled {
            self.trace.clear();
        }
    }

    /// Seed `PI_DRAM_ADDR` and `PI_CART_ADDR` with the measured post-IPL3
    /// handoff state before cartridge entry executes.
    pub fn install_ipl3_pi_exit(&mut self, exit: crate::Ipl3PiExit) {
        self.pi_dram_addr = RdramAddr::from_offset(exit.dram_addr.offset() & 0x00ff_fffe);
        self.pi_cart_addr = exit.cart_addr & !1;
    }

    /// Shim entry path. Raw MMIO converges here after latching its registers.
    pub fn start_pi_dma(&mut self, request: PiDmaRequest) -> Result<(), DeviceFault> {
        let (physical, deadline) = self.preflight_pi_dma(request)?;
        self.pi_cart_addr = physical & !1;
        self.admit_pi_dma(request, deadline, PiBytes::AtCompletion);
        Ok(())
    }

    /// Move the admitted PI transfer's bytes now, leaving the completion
    /// (busy clear, interrupt, notification) on the already-scheduled
    /// deadline. Hardware streams the bytes during the transfer window -- for
    /// the sub-millisecond transfers game audio drivers race (issue a ROM
    /// sample fill, then dispatch the RSP task without waiting on the
    /// completion queue), the bytes are in RDRAM long before any reader.
    /// Deferring the copy to the deadline event let dispatched RSP tasks read
    /// stale RDRAM that real hardware never shows them.
    pub fn commit_admitted_pi_dma_bytes<M: DmaMemory + ?Sized>(
        &mut self,
        rdram: &mut M,
    ) -> Result<(), DeviceFault> {
        self.commit_admitted_pi_dma_bytes_with_dom2_handler(
            rdram,
            &mut crate::DefaultSramDom2DmaHandler,
        )
    }

    pub fn commit_admitted_pi_dma_bytes_with_dom2_handler<
        M: DmaMemory + ?Sized,
        H: crate::PiDom2DmaHandler + ?Sized,
    >(
        &mut self,
        rdram: &mut M,
        dom2_handler: &mut H,
    ) -> Result<(), DeviceFault> {
        let pending = self
            .pending_pi
            .expect("commit_admitted_pi_dma_bytes: no admitted PI transfer");
        assert_eq!(
            pending.bytes,
            PiBytes::AtCompletion,
            "commit_admitted_pi_dma_bytes: bytes already committed"
        );
        let request = pending.request;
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
        self.record(DeviceTraceKind::PiBytesCommitted(request));
        self.pending_pi
            .as_mut()
            .expect("admitted PI transfer vanished during byte commit")
            .bytes = PiBytes::Moved;
        Ok(())
    }

    /// Move a not-yet-admitted (queued) PI transfer's bytes now. The manager
    /// serializes admissions, but hardware drains a burst of queued transfers
    /// in microseconds -- the bytes are in memory long before any guest read.
    /// When the transfer is later admitted, the issuer marks it precommitted
    /// via [`Self::mark_admitted_pi_dma_bytes_precommitted`] so the deadline
    /// event does not copy again.
    pub fn commit_queued_pi_dma_bytes<M: DmaMemory + ?Sized>(
        &mut self,
        rdram: &mut M,
        request: PiDmaRequest,
    ) -> Result<(), DeviceFault> {
        self.commit_queued_pi_dma_bytes_with_dom2_handler(
            rdram,
            request,
            &mut crate::DefaultSramDom2DmaHandler,
        )
    }

    pub fn commit_queued_pi_dma_bytes_with_dom2_handler<
        M: DmaMemory + ?Sized,
        H: crate::PiDom2DmaHandler + ?Sized,
    >(
        &mut self,
        rdram: &mut M,
        request: PiDmaRequest,
        dom2_handler: &mut H,
    ) -> Result<(), DeviceFault> {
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
        crate::device_history::note_early_pi_copy(self.now, request);
        Ok(())
    }

    /// Record that the admitted PI transfer's bytes were already moved by the
    /// issuer (a managed shim's eager commit while this transfer was queued).
    /// The deadline event then reuses this evidence instead of copying again.
    pub fn mark_admitted_pi_dma_bytes_precommitted(&mut self) {
        let pending = self
            .pending_pi
            .as_mut()
            .expect("mark_admitted_pi_dma_bytes_precommitted: no admitted PI transfer");
        assert_eq!(
            pending.bytes,
            PiBytes::AtCompletion,
            "mark_admitted_pi_dma_bytes_precommitted: bytes already committed"
        );
        let request = pending.request;
        pending.bytes = PiBytes::Moved;
        crate::device_history::note_start_after_early_pi_copy(&request);
        self.record(DeviceTraceKind::PiBytesCommitted(request));
    }

    /// Whether `PI_CART_ADDR` currently targets PI Domain 2 Address 2
    /// (`0x0800_0000..0x1000_0000`, cartridge SRAM / FlashRAM window).
    pub const fn pi_cart_addr_is_dom2(&self) -> bool {
        self.pi_cart_addr >= PI_DOM2_ADDR2_START && self.pi_cart_addr < PI_DOM2_ADDR2_END
    }

    /// Monotonic count of completed cartridge-ROM-to-RDRAM PI DMAs in this
    /// simulation timeline.
    pub const fn completed_rom_to_rdram_dmas(&self) -> u64 {
        self.completed_rom_to_rdram_dmas
    }

    /// Start the transfer a length-register write asks for. A read from the
    /// cartridge bus lands block by block. The save domain stays whole: its
    /// devices (`PiDom2DmaHandler`) and the save journal see one access.
    pub(crate) fn start_latched_pi_dma_at(
        &mut self,
        request: PiDmaRequest,
        elapsed: Cycles,
    ) -> Result<(), DeviceFault> {
        let (_, completes_at) = self.preflight_pi_dma_at(request, elapsed)?;
        let by_block = request.direction == DmaDirection::ToRdram
            && request.domain() == PiDomain::Domain1;
        if !by_block {
            self.admit_pi_dma(request, completes_at, PiBytes::AtCompletion);
            return Ok(());
        }
        let started_at = self
            .now
            .checked_add(elapsed)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let progress = PiBlockProgress {
            started_at,
            completes_at,
            timing: self.pi_domain_timing(request.domain()),
            landed: 0,
        };
        let first = self.next_pi_block(request, progress).lands_at;
        self.admit_pi_dma(request, first, PiBytes::Blocks(progress));
        Ok(())
    }

    /// The next stretch of blocks to land. No source gives the time of one
    /// block, so it lands when a transfer that ends with it would complete
    /// (docs/HARDWARE-AMBIGUITY.md, 60). That equation is not monotonic in the
    /// length, so a block never lands after the transfer completes, and one
    /// that would land before its predecessor lands with it.
    pub(crate) fn next_pi_block(
        &self,
        request: PiDmaRequest,
        progress: PiBlockProgress,
    ) -> PiBlockLanding {
        let blocks = crate::pi_blocks::PiBlocks::new(request.dram_addr.offset(), request.len);
        let lands_at = |end: u32| {
            if end == blocks.fetched() {
                return progress.completes_at;
            }
            let prefix = PiDmaRequest { len: end, ..request };
            let latency = self.pi_timing.completion_latency(prefix, progress.timing);
            progress
                .started_at
                .checked_add(latency)
                .map_or(progress.completes_at, |at| at.min(progress.completes_at))
        };
        let mut end = blocks.block_end(progress.landed);
        let at = lands_at(end);
        if at == progress.completes_at {
            return PiBlockLanding { lands_at: at, end: blocks.fetched(), last: true };
        }
        while lands_at(blocks.block_end(end)) <= at {
            end = blocks.block_end(end);
        }
        PiBlockLanding { lands_at: at, end, last: false }
    }

    pub(crate) fn preflight_pi_dma(
        &self,
        request: PiDmaRequest,
    ) -> Result<(u32, crate::EmulatedInstant), DeviceFault> {
        self.preflight_pi_dma_at(request, Cycles::ZERO)
    }

    pub(crate) fn preflight_pi_dma_at(
        &self,
        request: PiDmaRequest,
        elapsed: Cycles,
    ) -> Result<(u32, crate::EmulatedInstant), DeviceFault> {
        if self.pending_pi.is_some() {
            return Err(DeviceFault::PiBusy);
        }
        if request.len == 0 {
            return Err(DeviceFault::ZeroLengthPiDma);
        }
        let physical = physical_pi_device_range(request.device, request.len)?;
        let timing = self.pi_domain_timing(request.domain());
        let start = self
            .now
            .checked_add(elapsed)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let deadline = start
            .checked_add(self.pi_timing.completion_latency(request, timing))
            .ok_or(DeviceFault::DeadlineOverflow)?;
        self.next_event_sequence
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        Ok((physical, deadline))
    }

    pub(crate) fn admit_pi_dma(
        &mut self,
        request: PiDmaRequest,
        event_at: crate::EmulatedInstant,
        bytes: PiBytes,
    ) {
        let token = self.next_event_sequence;
        self.next_event_sequence = self
            .next_event_sequence
            .checked_add(1)
            .expect("preflight PI event sequence overflow");
        self.pi_dram_addr = request.dram_addr;
        self.pi_status = PI_STATUS_DMA_BUSY;
        self.pending_pi = Some(PendingPi {
            token,
            request,
            bytes,
        });
        self.events
            .insert((event_at, token), DeviceEvent::Pi { token });
        self.record(DeviceTraceKind::PiDmaStarted(request));
    }

    /// Enqueue one AI buffer in the hardware's current/next two-slot FIFO.
    /// Timing uses the exact public `VI_CLOCK / (DACRATE + 1)` rational and
    /// four bytes per stereo 16-bit frame; the one final ceiling prevents a
    /// nonempty buffer from completing early without feeding the truncated
    /// integer ABI playback rate back into the device clock.
    pub fn start_ai_dma(&mut self, request: AiDmaRequest) -> Result<(), DeviceFault> {
        self.accept_ai_dma(request, false).map(|_| ())
    }

    pub(crate) fn accept_ai_dma(
        &mut self,
        request: AiDmaRequest,
        allow_24bit_wrap: bool,
    ) -> Result<AiDmaAdmission, DeviceFault> {
        let address = request.dram_addr.offset();
        if address & !AI_DRAM_ADDR_MASK != 0 {
            return Err(DeviceFault::InvalidAiDramAddress { address });
        }
        if request.len == 0 {
            return Err(DeviceFault::ZeroLengthAiDma);
        }
        if request.len & !AI_LEN_MASK != 0 {
            return Err(DeviceFault::InvalidAiDmaLength { len: request.len });
        }
        // Hardware AI splits its 24-bit DMA address counter into bits 0..=12
        // (8 KiB page offset) and bits 13..=23 (page number) with a one-cycle
        // delayed carry latch (`ares/n64/ai/ai.cpp:38-45`). A nonzero transfer
        // ending on an exact 8 KiB boundary leaves the carry latched for the
        // first word of the subsequent nonzero transfer, adding +0x2000 mod 2^24.
        let effective_address = address.wrapping_add(if self.ai_dma_address_carry {
            AI_DMA_CARRY_PAGE_BYTES
        } else {
            0
        }) & AI_DRAM_ADDR_MASK;
        if !allow_24bit_wrap
            && effective_address
                .checked_add(request.len)
                .is_none_or(|end| end > AI_DRAM_DOMAIN_END)
        {
            return Err(DeviceFault::AiDmaRangeOverflow {
                address: effective_address,
                len: request.len,
            });
        }
        if request.sample_rate_hz == 0 {
            return Err(DeviceFault::ZeroAiSampleRate);
        }
        let register_rate = self.ai_sample_rate_hz()?;
        if request.sample_rate_hz != register_rate {
            return Err(DeviceFault::AiSampleRateMismatch {
                request: request.sample_rate_hz,
                register: register_rate,
            });
        }
        if self.ai_fifo_full() {
            return Err(DeviceFault::AiFull);
        }
        let effective_request = AiDmaRequest {
            dram_addr: RdramAddr::from_offset(effective_address),
            ..request
        };
        let next_carry = effective_address.wrapping_add(request.len) & AI_DMA_CARRY_PAGE_MASK == 0;
        let id = AiDmaId::new(self.next_ai_dma_id);
        let next_ai_dma_id = self
            .next_ai_dma_id
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let start = if let Some(current) = self.current_ai {
            if current.deadline != current.started_at && self.ai_control & 1 != 0 {
                self.prepare_ai_dma(id, effective_request, current.deadline)?;
            }
            self.ai_dram_addr = request.dram_addr;
            self.queued_ai = Some(QueuedAi {
                id,
                request: effective_request,
            });
            None
        } else {
            if self.ai_control & 1 != 0 && self.ai_bitrate != 0 {
                let prepared = self.prepare_ai_dma(id, effective_request, self.now)?;
                self.ai_dram_addr = request.dram_addr;
                self.commit_ai_dma(prepared);
                Some(AiDmaStart {
                    id,
                    request: effective_request,
                    started_at: self.now,
                    dacrate: self.ai_dacrate,
                })
            } else {
                // AI_LEN fills the FIFO even while CONTROL disables the DAC.
                // The zero-duration marker owns the current FIFO slot without
                // scheduling a completion; the 0->1 CONTROL transition below
                // replaces it with a timed transfer at that exact guest cycle.
                self.current_ai = Some(PendingAi {
                    paused_remaining: None,
                    id,
                    token: self.next_event_sequence,
                    request: effective_request,
                    started_at: self.now,
                    deadline: self.now,
                });
                self.ai_dram_addr = request.dram_addr;
                None
            }
        };
        self.ai_dma_address_carry = next_carry;
        self.next_ai_dma_id = next_ai_dma_id;
        Ok(AiDmaAdmission {
            id,
            request: effective_request,
            start,
        })
    }

    /// Enqueue one masked-zero (`(value & AI_LEN_MASK) == 0`) raw `AI_LEN_REG`
    /// write according to ISC ares (`ares/n64/ai/io.cpp:36-45`,
    /// `ares/n64/ai/ai.cpp:35-58`).
    ///
    /// Unlike typed [`Self::start_ai_dma`], hardware `AI_LEN` accepts a zero
    /// masked byte count into an available FIFO slot:
    /// - 2 occupied slots (`FULL`): ignored without side effects.
    /// - 0 occupied slots: occupies slot 0, asserts `MI_INTR_AI` immediately,
    ///   and schedules deterministic 1-sample-tick retirement (`deadline >
    ///   started_at`, never colliding with the `deadline == started_at`
    ///   CONTROL-dormant sentinel).
    /// - 1 occupied slot: occupies slot 1 (`AI_STATUS_FULL`) without aborting
    ///   slot 0; promotion when slot 0 retires asserts `MI_INTR_AI` and
    ///   retires slot 1 on the following DAC sample tick.
    ///
    /// Because `ares/n64/ai/ai.cpp:38,50` gates only nonzero RDRAM word reads
    /// on `dmaEnable` while retiring `dmaLength[0] == 0` unconditionally on
    /// the sample tick, a zero-length current slot always schedules its sample
    /// tick retirement regardless of `ai_control` and never emits a host PCM
    /// admission or start effect.
    pub(crate) fn accept_raw_zero_ai_len(&mut self) -> Result<DeviceMmioWriteEffect, DeviceFault> {
        let sample_rate_hz = self.ai_sample_rate_hz()?;
        if self.ai_fifo_full() {
            return Ok(DeviceMmioWriteEffect::None);
        }
        let id = AiDmaId::new(self.next_ai_dma_id);
        let next_ai_dma_id = self
            .next_ai_dma_id
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let request = AiDmaRequest {
            dram_addr: self.ai_dram_addr,
            len: 0,
            sample_rate_hz,
        };
        if let Some(current) = self.current_ai {
            if current.deadline != current.started_at {
                self.prepare_ai_dma(id, request, current.deadline)?;
            }
            self.queued_ai = Some(QueuedAi { id, request });
            self.next_ai_dma_id = next_ai_dma_id;
        } else {
            if self.ai_bitrate == 0 {
                self.current_ai = Some(PendingAi {
                    id,
                    token: self.next_event_sequence,
                    request,
                    started_at: self.now,
                    deadline: self.now,
                    paused_remaining: None,
                });
            } else {
                let prepared = self.prepare_ai_dma(id, request, self.now)?;
                self.commit_ai_slot(prepared);
            }
            self.next_ai_dma_id = next_ai_dma_id;
            self.raise_interrupt(InterruptSource::Ai);
        }
        Ok(DeviceMmioWriteEffect::None)
    }

    pub(crate) fn prepare_ai_dma(
        &self,
        id: AiDmaId,
        request: AiDmaRequest,
        started_at: crate::EmulatedInstant,
    ) -> Result<PendingAi, DeviceFault> {
        let deadline = self.ai_dma_deadline(request.len, started_at, self.ai_dacrate)?;
        let token = self.next_event_sequence;
        self.next_event_sequence
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        Ok(PendingAi {
            paused_remaining: None,
            id,
            token,
            request,
            started_at,
            deadline,
        })
    }

    pub(crate) fn ai_dma_deadline(
        &self,
        len: u32,
        started_at: crate::EmulatedInstant,
        dacrate: u32,
    ) -> Result<crate::EmulatedInstant, DeviceFault> {
        const BYTES_PER_STEREO_FRAME: u128 = 4;
        let tv_type = self.tv_type.ok_or(DeviceFault::AiClockUnconfigured)?;
        // Nonzero lengths are multiples of 8 (>= 2 stereo frames); a zero-length
        // FIFO slot transfers zero frames and retires on the next DAC sample tick.
        let sample_ticks = (u128::from(len) / BYTES_PER_STEREO_FRAME).max(1);
        let duration = (sample_ticks * u128::from(CPU_CLOCK_HZ) * u128::from(dacrate + 1))
            .div_ceil(u128::from(tv_type.vi_clock_hz()));
        let duration = u64::try_from(duration.max(1)).map_err(|_| DeviceFault::DeadlineOverflow)?;
        started_at
            .checked_add(Cycles::new(duration))
            .ok_or(DeviceFault::DeadlineOverflow)
    }

    pub(crate) fn commit_ai_dma(&mut self, pending: PendingAi) {
        debug_assert_ne!(
            pending.request.len, 0,
            "commit_ai_dma requires a nonzero PCM transfer"
        );
        self.commit_ai_slot(pending);
    }

    pub(crate) fn commit_ai_slot(&mut self, pending: PendingAi) {
        self.next_event_sequence = pending
            .token
            .checked_add(1)
            .expect("AI admission preflight proved the event sequence increment");
        self.current_ai = Some(pending);
        self.events.insert(
            (pending.deadline, pending.token),
            DeviceEvent::Ai {
                token: pending.token,
            },
        );
        if pending.request.len != 0 {
            self.record(DeviceTraceKind::AiDmaStarted(pending.request));
        }
    }

    pub fn start_si_dma(&mut self, request: SiDmaRequest) -> Result<(), DeviceFault> {
        self.start_si_dma_at(request, Cycles::ZERO)
    }

    pub(crate) fn start_si_dma_at(
        &mut self,
        request: SiDmaRequest,
        elapsed: Cycles,
    ) -> Result<(), DeviceFault> {
        assert!(
            matches!(request.kind, SiDmaKind::DramToPif | SiDmaKind::PifToDram),
            "Controller Manager SI DMA {:?} must use start_controller_si_dma",
            request.kind
        );
        if self.pending_si.is_some() {
            self.si_dma_error = true;
            return Err(DeviceFault::SiBusy);
        }
        let latency = self.effective_si_latency(request.kind, &self.pif_ram, self.pif_latch);
        let start = self
            .now
            .checked_add(elapsed)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let deadline = start
            .checked_add(latency)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let token = self.next_event_sequence;
        self.next_event_sequence = self
            .next_event_sequence
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        self.si_dram_addr = request.dram_addr;
        self.pending_si = Some(PendingSi::Dma {
            token,
            request,
            staged_write: None,
        });
        self.events
            .insert((deadline, token), DeviceEvent::Si { token });
        self.record(DeviceTraceKind::SiDmaStarted(request));
        Ok(())
    }

    /// Stage the 64-byte RDRAM source payload captured at `DramToPif` admission
    /// so later cached CPU stores in Play mode (which mutate RDRAM directly in
    /// the absence of a write-back data cache) cannot corrupt an in-flight SI
    /// write before `SiBytesCommitted` (docs/HARDWARE-AMBIGUITY.md entry 63).
    pub fn stage_pending_si_write(&mut self, bytes: [u8; 64]) {
        match &mut self.pending_si {
            Some(PendingSi::Dma {
                request,
                staged_write,
                ..
            }) if request.kind == SiDmaKind::DramToPif => {
                assert!(
                    staged_write.is_none(),
                    "pending SI DramToPif write already has staged bytes"
                );
                *staged_write = Some(bytes);
            }
            other => panic!(
                "stage_pending_si_write requires an active DramToPif transfer, found {other:?}"
            ),
        }
    }

    /// Mirror a real device-to-RDRAM DMA commit (SP `RspToRdram` or PI
    /// `ToRdram`) into any overlapping bytes of a staged `DramToPif` buffer so
    /// hardware DMA ordering stays coherent while Play-mode cached CPU stores
    /// remain isolated from the in-flight SI transfer.
    pub(crate) fn refresh_staged_si_write_range<M: DmaMemory + ?Sized>(
        &mut self,
        rdram: &M,
        write_start: usize,
        write_len: usize,
    ) {
        let Some(PendingSi::Dma {
            request,
            staged_write: Some(staged),
            ..
        }) = &mut self.pending_si
        else {
            return;
        };
        if request.kind != SiDmaKind::DramToPif || write_len == 0 {
            return;
        }
        let si_start = request.dram_addr.offset() as usize;
        let si_end = si_start + request.installed_bytes(rdram.installed_len());
        let write_end = write_start.saturating_add(write_len).min(rdram.installed_len());
        let overlap_start = si_start.max(write_start);
        let overlap_end = si_end.min(write_end);
        if overlap_start < overlap_end {
            let refreshed = rdram.dma_read_bytes_flat(overlap_start, overlap_end - overlap_start);
            staged[overlap_start - si_start..overlap_end - si_start].copy_from_slice(&refreshed);
        }
    }

    /// Admit a Controller Manager SI request and atomically stage its 64-byte
    /// PIF command image so hardware Joybus wire latency is computed from the
    /// staged frame itself, while preserving the invariant that a rejected
    /// overlap or deadline overflow leaves live PIF RAM untouched.
    pub fn start_controller_si_dma(
        &mut self,
        request: SiDmaRequest,
        command: [u8; 64],
    ) -> Result<(), DeviceFault> {
        assert!(
            matches!(
                request.kind,
                SiDmaKind::ControllerQuery | SiDmaKind::ControllerRead
            ),
            "controller SI DMA requires ControllerQuery or ControllerRead"
        );
        if self.pending_si.is_some() {
            self.si_dma_error = true;
            return Err(DeviceFault::SiBusy);
        }
        let latch = PifDmaLatch {
            joybus_frame_configured: true,
        };
        let latency = self.effective_si_latency(request.kind, &command, latch);
        let deadline = self
            .now
            .checked_add(latency)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let token = self.next_event_sequence;
        self.next_event_sequence = self
            .next_event_sequence
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        self.pif_ram = command;
        self.pif_latch = latch;
        self.si_dram_addr = request.dram_addr;
        self.pending_si = Some(PendingSi::Dma {
            token,
            request,
            staged_write: None,
        });
        self.events
            .insert((deadline, token), DeviceEvent::Si { token });
        self.record(DeviceTraceKind::SiDmaStarted(request));
        Ok(())
    }

    pub(crate) fn validate_sp_dma(request: SpDmaRequest) -> Result<(), DeviceFault> {
        let row_stride = request
            .line_len()
            .checked_add(request.skip())
            .ok_or(DeviceFault::SpDmaDramRangeOverflow { request })?;
        let last_row = request
            .line_count()
            .saturating_sub(1)
            .checked_mul(row_stride)
            .ok_or(DeviceFault::SpDmaDramRangeOverflow { request })?;
        let end = (request.dram_addr.offset() as usize)
            .checked_add(last_row)
            .and_then(|start| start.checked_add(request.line_len()))
            .ok_or(DeviceFault::SpDmaDramRangeOverflow { request })?;
        if end > 0x0100_0000 {
            return Err(DeviceFault::SpDmaDramRangeOverflow { request });
        }
        Ok(())
    }

    pub(crate) fn begin_sp_dma(&mut self, request: SpDmaRequest) -> Result<(), DeviceFault> {
        self.begin_sp_dma_at(request, Cycles::ZERO)
    }

    pub(crate) fn begin_sp_dma_at(
        &mut self,
        request: SpDmaRequest,
        elapsed: Cycles,
    ) -> Result<(), DeviceFault> {
        // RSP Programmer's Guide p. 96: eight bytes per RCP clock.
        // Each aligned descriptor has one setup, including strided transfers.
        let beats =
            u64::try_from(request.total_bytes() / 8).map_err(|_| DeviceFault::DeadlineOverflow)?;
        let transfer_cycles = (beats * 3).div_ceil(2);
        let latency = self
            .sp_dma_setup_cycles
            .checked_add(Cycles::new(transfer_cycles))
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let start = self
            .now
            .checked_add(elapsed)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let deadline = start
            .checked_add(latency)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        let token = self.next_event_sequence;
        self.next_event_sequence = self
            .next_event_sequence
            .checked_add(1)
            .ok_or(DeviceFault::DeadlineOverflow)?;
        self.active_sp_dma = Some(PendingSpDma { token, request });
        self.sp_dma_readback = request.readback_at_start();
        self.events
            .insert((deadline, token), DeviceEvent::SpDma { token });
        self.record(DeviceTraceKind::SpDmaStarted(request));
        Ok(())
    }

    pub(crate) fn start_sp_dma_at(
        &mut self,
        request: SpDmaRequest,
        elapsed: Cycles,
    ) -> Result<(), DeviceFault> {
        Self::validate_sp_dma(request)?;
        if self.active_sp_dma.is_none() {
            self.begin_sp_dma_at(request, elapsed)
        } else if self.queued_sp_dma.is_none() {
            self.queued_sp_dma = Some(request);
            self.record(DeviceTraceKind::SpDmaQueued(request));
            Ok(())
        } else {
            Err(DeviceFault::SpDmaFull)
        }
    }

    /// A CPU write to `SP_STATUS`.
    pub fn write_sp_status(&mut self, command: u32) {
        self.apply_sp_status_command(command);
        if decode_exclusive_clear_set(command, SP_CLR_YIELD, SP_SET_YIELD)
            == Some(ExclusiveClearSetCommand::Set)
        {
            self.answer_sp_yield_request();
        }
    }

    /// End a whole-run task early now that the CPU asks it to yield. Its results
    /// are already in memory, so it reports that it finished. The status commands
    /// it has not issued yet keep their order in front of its completion, and the
    /// FullSync of its own completion plan still follows by one cycle. Any other DP
    /// completion stays, and so does a `DpcRetire`: the RDP's work takes as long as
    /// before.
    fn answer_sp_yield_request(&mut self) {
        let SpYieldResponse::FinishEarly { delay_cycles } = self.sp_yield_response else {
            return;
        };
        let token = self.pending_sp.expect("a yield response belongs to a pending SP task");
        let SpHaltWait::CompletesAt(stop) = self.sp_halt_wait() else {
            unreachable!("a whole-run SP task has its completion scheduled");
        };
        let Some(early) = self.now.checked_add(delay_cycles).filter(|early| *early < stop) else {
            return;
        };
        let moved: Vec<_> = self
            .events
            .iter()
            .filter_map(|(&(at, sequence), &event)| {
                let to = match event {
                    DeviceEvent::Dp { token } if self.sp_full_sync == Some(token) => {
                        early.checked_add(Cycles::new(1))?
                    }
                    event if at > early && event.belongs_to_sp_task(token) => early,
                    _ => return None,
                };
                Some(((at, sequence), (to, sequence), event))
            })
            .collect();
        for (from, to, event) in moved {
            self.events.remove(&from);
            self.events.insert(to, event);
        }
        crate::rcp_trace::record(crate::rcp_trace::Event::Deadline {
            token,
            at: early.get(),
        });
    }

    /// Forget the pending SP task, which completed or was halted, and return its token.
    pub(crate) fn end_sp_task(&mut self) -> Option<u64> {
        self.sp_yield_response = SpYieldResponse::RunsToCompletion;
        self.sp_full_sync = None;
        self.pending_sp.take()
    }

    /// Apply the clear/set pairs of an `SP_STATUS` command of the CPU or of the RSP itself.
    pub(crate) fn apply_sp_status_command(&mut self, command: u32) {
        self.observe_sp(crate::rcp_trace::SpEdge::BeforeWrite, Some(command));
        match decode_exclusive_clear_set(command, SP_CLR_HALT, SP_SET_HALT) {
            Some(ExclusiveClearSetCommand::Clear) => {
                self.sp_status &= !SP_STATUS_HALT;
            }
            Some(ExclusiveClearSetCommand::Set) => {
                self.sp_status |= SP_STATUS_HALT;
                // Halting the RSP stops any in-flight task immediately so its
                // deferred completion and signal writes cannot fire while halted
                // or collide with a subsequent clear-halt start.
                if let Some(token) = self.end_sp_task() {
                    self.events.retain(|_, event| !event.belongs_to_sp_task(token));
                }
            }
            None => {}
        }
        if command & (1 << 2) != 0 {
            self.sp_status &= !SP_STATUS_BROKE;
        }
        match decode_exclusive_clear_set(command, SP_CLR_INTR, SP_SET_INTR) {
            Some(ExclusiveClearSetCommand::Clear) => {
                self.clear_interrupt(InterruptSource::Sp);
            }
            Some(ExclusiveClearSetCommand::Set) => {
                self.raise_interrupt(InterruptSource::Sp);
            }
            None => {}
        }
        apply_sp_status_flag_commands(&mut self.sp_status, command);
        self.observe_sp(crate::rcp_trace::SpEdge::AfterWrite, Some(command));
    }

    pub(crate) fn observe_sp(&self, edge: crate::rcp_trace::SpEdge, command: Option<u32>) {
        if crate::rcp_trace::active() {
            crate::rcp_trace::record(crate::rcp_trace::Event::Sp {
                edge,
                token: self.pending_sp,
                pc: self.sp_pc,
                status: self.sp_status(),
                command,
            });
        }
    }
}

#[cfg(test)]
mod ai_sample_period_tests {
    use super::AiSamplePeriod;

    #[test]
    fn exact_period_retains_the_fraction_discarded_by_whole_hz() {
        let period = AiSamplePeriod::new(48_681_812, 1_520);
        assert_eq!(period.video_clock_hz(), 48_681_812);
        assert_eq!(period.dacrate_plus_one(), 1_520);
        assert_eq!(period.floor_hz(), 32_027);
        assert_eq!(
            period.video_clock_hz() % period.dacrate_plus_one(),
            772,
            "the vector must exercise a non-integral physical sample rate"
        );
    }
}
