//! The device fabric's part of a save state.

use super::*;
use crate::rom::PendingEepromWrite;
use crate::{state_enum, state_owner, state_struct, EmulatedInstant};

state_struct!(Cycles { 0 });
state_struct!(AiDmaId { 0 });
state_struct!(AiDmaRequest { dram_addr, len, sample_rate_hz });
state_struct!(PiDmaRequest { direction, dram_addr, device, len });
state_struct!(SiDmaRequest { kind, dram_addr });
state_struct!(SpDmaRequest { direction, mem_addr, dram_addr, encoded_len });
state_struct!(SpDmaReadback { mem_addr, dram_addr, length });
state_struct!(PiDomainTiming { latency, pulse_width, page_size, release });
state_struct!(PiCartWrite { word, expires_at });
state_struct!(InterruptOccurrence { source, at, event_sequence });
state_struct!(StalledDpc { source, command_start, exposed_end, bytes_required, retained_words });
state_struct!(PendingPi { token, request, bytes });
state_struct!(PiBlockProgress { started_at, completes_at, timing, landed });
state_struct!(PendingAi { paused_remaining, id, token, request, started_at, deadline });
state_struct!(QueuedAi { id, request });
state_struct!(PendingSpDma { token, request });
state_struct!(DpcCounter24 { 0 });
state_struct!(DpcRegisters { start, end, current, status, clock, busy, pipe_busy, tmem_busy });
state_struct!(PendingDpcRetirement { token, deadline, completion, redeemed });
state_struct!(PendingDpcPublication { retirement_token, event_token, run, deadline, redeemed });
state_struct!(PifDmaLatch { joybus_frame_configured });

state_enum!(DpcSubmissionSource { 0 => Rdram, 1 => Dmem });
state_enum!(DpcRetirementCompletion { 0 => FullSync, 1 => NoInterrupt });
state_enum!(PiBytes {
    0 => AtCompletion,
    1 => Moved,
    2 => Blocks { 0 progress },
});
state_enum!(PifControlCommand { 0 => TerminateBoot, 1 => WordWrite });
state_enum!(SpYieldResponse {
    0 => RunsToCompletion,
    1 => FinishEarly { delay_cycles delay_cycles },
});
state_enum!(SpDmaDirection { 0 => RdramToRsp, 1 => RspToRdram });
state_enum!(SiDmaKind { 0 => DramToPif, 1 => PifToDram, 2 => ControllerQuery, 3 => ControllerRead });
state_enum!(InterruptSource { 0 => Sp, 1 => Si, 2 => Ai, 3 => Vi, 4 => Pi, 5 => Dp });
state_enum!(PendingSi {
    0 => Dma { token token, request request, staged_write staged_write },
    1 => PifControl { token token, command command },
});
state_enum!(DeviceEvent {
    0 => Pi { token token },
    1 => Ai { token token },
    2 => Si { token token },
    3 => PifControl { token token },
    4 => SpDma { token token },
    5 => Vi { token token },
    6 => Sp { token token, raw_break raw_break },
    7 => SpSignal { token token, command command },
    8 => Dp { token token },
    9 => DpcRetire { token token },
    10 => DpcPublish { token token, run run },
});

state_owner! {
    /// Every guest-visible register, queue and scheduled event of the fabric.
    /// The cartridge and its save device travel in [`CartridgeSaveState`].
    struct FabricRegisters for [R: RomStorage, T: PiTimingModel] DeviceFabric<R, T> {
        saved {
            now: EmulatedInstant,
            pi_dram_addr: RdramAddr,
            pi_cart_addr: u32,
            pi_status: u32,
            cart_write: Option<PiCartWrite>,
            mi_pending: u32,
            mi_mask: u32,
            mi_interrupt_occurrences: [Option<InterruptOccurrence>; 6],
            pi_domain1: PiDomainTiming,
            pi_domain2: PiDomainTiming,
            pending_pi: Option<PendingPi>,
            completed_rom_to_rdram_dmas: u64,
            ai_dram_addr: RdramAddr,
            ai_control: u32,
            ai_dacrate: u32,
            ai_bitrate: u32,
            current_ai: Option<PendingAi>,
            queued_ai: Option<QueuedAi>,
            ai_dma_address_carry: bool,
            next_ai_dma_id: u64,
            dpc: DpcRegisters,
            stalled_dpc: Option<StalledDpc>,
            pending_dpc_retirements: VecDeque<PendingDpcRetirement>,
            pending_dpc_publications: VecDeque<PendingDpcPublication>,
            si_dram_addr: RdramAddr,
            diagnostics: DiagnosticRegisters,
            si_word_addr: u16,
            si_word_data: u32,
            si_dma_error: bool,
            pending_si: Option<PendingSi>,
            pif_ram: [u8; 64],
            pif_latch: PifDmaLatch,
            rsp_memory: RspMemory,
            sp_mem_addr: RspMemAddr,
            sp_dram_addr: RdramAddr,
            sp_dma_readback: SpDmaReadback,
            sp_status: u32,
            sp_pc: u32,
            sp_semaphore: bool,
            active_sp_dma: Option<PendingSpDma>,
            queued_sp_dma: Option<SpDmaRequest>,
            vi_registers: [u32; 14],
            tv_type: Option<TvType>,
            vi_field_interval: Option<Cycles>,
            vi_epoch: EmulatedInstant,
            pending_vi: Option<u64>,
            pending_sp: Option<u64>,
            sp_yield_response: SpYieldResponse,
            sp_full_sync: Option<u64>,
            pending_dp: Option<u64>,
            events: BTreeMap<(EmulatedInstant, u64), DeviceEvent>,
            next_event_sequence: u64,
        }
        // `pending_dpc` is absent at every savable instant; the rest is host
        // policy or diagnostic history.
        kept {
            pi_dma,
            pi_timing,
            pending_dpc,
            si_latency_override,
            pif_control_latency,
            sp_dma_setup_cycles,
            trace,
            trace_enabled,
            trace_summary,
            next_trace_sequence,
        }
    }
}

/// Why a session cannot be saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveBlocker {
    /// Work is in flight; a later scheduling step can be saved.
    Busy(&'static str),
    /// This kind of session can never be saved.
    Unsupported(&'static str),
}

/// The cartridge save chip as the guest sees it at the saved instant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CartridgeSaveState {
    pub bytes: Option<Vec<u8>>,
    pi_buffer: crate::pi_blocks::PiBuffer,
    pi_bus_latch: u32,
    pending_eeprom_write: Option<PendingEepromWrite>,
}
state_struct!(CartridgeSaveState { bytes, pi_buffer, pi_bus_latch, pending_eeprom_write });

/// Pointer-free fabric state, ready to encode.
#[derive(Clone)]
pub struct DeviceFabricState {
    registers: FabricRegisters,
    pub cartridge: CartridgeSaveState,
}
state_struct!(DeviceFabricState { registers, cartridge });

impl<R: RomStorage, T: PiTimingModel> DeviceFabric<R, T> {
    /// Why the fabric cannot be saved at this instant: renderer work it is
    /// still waiting for is owned by a host-side token no file can carry.
    pub fn save_blocker(&self) -> Option<SaveBlocker> {
        if self.pending_dpc.is_some() {
            Some(SaveBlocker::Busy("a DPC submission is executing"))
        } else if self.pending_dpc_retirements.iter().any(|entry| !entry.redeemed)
            || self.pending_dpc_publications.iter().any(|entry| !entry.redeemed)
        {
            Some(SaveBlocker::Busy("a DPC batch is waiting for the renderer"))
        } else {
            None
        }
    }

    /// The AI FIFO's accepted transfers, playing one first, and the start of
    /// the playing one. A host that lost its queued PCM delivers these again.
    pub fn ai_dmas_in_flight(&self) -> (Vec<(AiDmaId, AiDmaRequest)>, Option<AiDmaStart>) {
        let start = self.current_ai.map(|dma| AiDmaStart {
            id: dma.id,
            request: dma.request,
            started_at: dma.started_at,
            dacrate: self.ai_dacrate,
        });
        let dmas = start
            .map(|start| (start.id, start.request))
            .into_iter()
            .chain(self.queued_ai.map(|dma| (dma.id, dma.request)))
            .filter(|(_, request)| request.len != 0)
            .collect();
        (dmas, start.filter(|start| start.request.len != 0))
    }

    pub fn save_state(&mut self) -> DeviceFabricState {
        assert_eq!(self.save_blocker(), None);
        DeviceFabricState {
            registers: FabricRegisters::capture(self),
            cartridge: CartridgeSaveState {
                bytes: self.pi_dma.save_snapshot_bytes(),
                pi_buffer: self.pi_dma.buffer,
                pi_bus_latch: self.pi_dma.bus_latch,
                pending_eeprom_write: self.pi_dma.pending_eeprom_write(),
            },
        }
    }

    /// Whether [`Self::load_state`] would install a save image of a different
    /// size than the cartridge has.
    pub fn accepts_cartridge_save(&self, state: &CartridgeSaveState) -> bool {
        self.pi_dma.save_len() == state.bytes.as_ref().map(Vec::len)
    }

    /// Replace the fabric's state. The host save store is written only when
    /// its bytes differ.
    pub fn load_state(&mut self, state: DeviceFabricState) {
        assert!(self.accepts_cartridge_save(&state.cartridge));
        let DeviceFabricState { registers, cartridge } = state;
        self.pending_dpc = None;
        registers.apply(self);
        self.pi_dma.buffer = cartridge.pi_buffer;
        self.pi_dma.bus_latch = cartridge.pi_bus_latch;
        self.pi_dma
            .load_save_state(cartridge.bytes.as_deref(), cartridge.pending_eeprom_write);
    }
}
