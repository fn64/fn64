//! The host StateCodec transfer is private to this build. Its shape is pinned
//! in fn64-abi, including the renderer's public save/load byte contract. Only
//! the field values below cross into F26 (see disposition.toml). In particular,
//! no StateCodec blob, native thread ID or media bytes enter machine.bin.
use super::{InGameSaves, StateFileError};
use crate::codec::{
    BoundedAscii, BoundedBytes, BoundedVec, FixedBytes, WireCodec, WireReader, WireWriter,
};
use crate::v26::*;

type Result<T> = std::result::Result<T, StateFileError>;
use StateFileError::Damaged;

impl From<crate::codec::WireDecodeError> for StateFileError {
    fn from(_: crate::codec::WireDecodeError) -> Self {
        Damaged
    }
}

pub fn separate(bytes: &[u8]) -> Result<(Machine, InGameSaves)> {
    let mut reader = WireReader::new(bytes);
    let mut machine = Machine::minimal_valid();
    machine.residual.events = BoundedVec::default();
    let mut media = InGameSaves {
        cartridge: None,
        controller_paks: [const { None }; 4],
    };
    Transfer::Read(&mut reader).owners(&mut machine, &mut media, 0)?;
    reader.finish()?;
    machine.validate().map_err(|_| Damaged)?;
    Ok((machine, media))
}

/// Called only after archive verification. Build all the replacement owners
/// off to the side, leaving compatibility checks and publication to the ABI.
pub fn join(mut machine: Machine, mut media: InGameSaves) -> Result<Vec<u8>> {
    machine.validate().map_err(|_| Damaged)?;
    // The host restarts these DMAs immediately on install. Use the same
    // address and length masks as DeviceFabric::accept_ai_dma, including
    // valid accesses through the unpopulated half of the 24-bit domain.
    let p = &machine.rcp;
    for request in [
        p.current_ai.map(|d| d.request),
        p.queued_ai.map(|d| d.request),
    ]
    .into_iter()
    .flatten()
    {
        if request.dram_addr & !fn64_runtime::AI_DRAM_ADDR_MASK != 0
            || request.len & !fn64_runtime::AI_LEN_MASK != 0
        {
            return Err(Damaged);
        }
    }
    if p.vi_field_interval == Some(0)
        || p.sp_status & fn64_runtime::device::SP_STATUS_HALT == 0
        || p.dpc.current < p.dpc.end
        || machine.cart.chip_kind.expected_media_size() != media.cartridge.as_ref().map(Vec::len)
    {
        return Err(Damaged);
    }
    let thread = fn64_abi::save_state::sole_save_thread().unwrap_or(0);
    let mut writer = WireWriter::with_capacity(RDRAM_BYTES + 32768);
    Transfer::Write(&mut writer).owners(&mut machine, &mut media, thread)?;
    Ok(writer.into_bytes())
}

// Integer widths, option tags, arrays, and the fixed records listed here
// agree in both codecs. Counts, sparse keys and changed enum tags do not.
enum Transfer<'a, 'b> {
    Read(&'a mut WireReader<'b>),
    Write(&'a mut WireWriter),
}

macro_rules! fields {
    ($io:ident, $($field:expr),+ $(,)?) => { $( $io.field(&mut $field)?; )+ };
}

impl Transfer<'_, '_> {
    fn field<T: WireCodec>(&mut self, field: &mut T) -> Result<()> {
        match self {
            Self::Read(reader) => *field = T::decode(reader)?,
            Self::Write(writer) => field.encode(writer),
        }
        Ok(())
    }

    fn value<T: WireCodec>(&mut self, mut value: T) -> Result<T> {
        self.field(&mut value)?;
        Ok(value)
    }

    fn require<T: WireCodec + Copy + PartialEq>(&mut self, expected: T) -> Result<()> {
        if self.value(expected)? != expected {
            return Err(Damaged);
        }
        Ok(())
    }

    fn count(&mut self, count: usize, max: u32) -> Result<usize> {
        let n = self.value(count as u64)?;
        if n > u64::from(max) {
            return Err(Damaged);
        }
        Ok(n as usize)
    }

    fn bytes(&mut self, value: &mut Vec<u8>, max: u32) -> Result<()> {
        let size = self.count(value.len(), max)?;
        self.raw(value, size)
    }

    fn raw(&mut self, value: &mut Vec<u8>, size: usize) -> Result<()> {
        match self {
            Self::Read(reader) => *value = reader.take(size, "owner image")?.to_vec(),
            Self::Write(writer) if value.len() == size => writer.write_raw(value),
            Self::Write(_) => return Err(Damaged),
        }
        Ok(())
    }

    fn name<const N: u32>(&mut self, name: &mut BoundedAscii<N>) -> Result<()> {
        let mut bytes = name.as_str().as_bytes().to_vec();
        self.bytes(&mut bytes, N)?;
        *name = BoundedAscii::try_new(String::from_utf8(bytes).map_err(|_| Damaged)?)?;
        Ok(())
    }

    fn records<T: WireCodec, const MAX: u32, const MIN: usize>(
        &mut self,
        records: &mut BoundedVec<T, MAX, MIN>,
    ) -> Result<()> {
        let count = self.count(records.as_slice().len(), MAX)?;
        match self {
            Self::Read(reader) => {
                for _ in 0..count {
                    records.try_push(T::decode(reader)?)?;
                }
            }
            Self::Write(writer) => {
                for item in records.as_slice() {
                    item.encode(writer);
                }
            }
        }
        Ok(())
    }

    fn owners(&mut self, m: &mut Machine, media: &mut InGameSaves, thread: u32) -> Result<()> {
        self.cpu(m)?;
        self.executor(m, media, thread)?;
        self.fabric(m, media)?;
        self.host(m)?;
        self.require(false)?; // suspended RSP phase
        self.name(&mut m.timing.rdp_policy)?;
        fields!(self, m.rdp.work_drawing, m.residual.legacy_mmio);
        self.renderer(m)?;
        self.require(RDRAM_BYTES as u64)?;
        self.field(&mut m.rdram.bytes)
    }

    fn cpu(&mut self, m: &mut Machine) -> Result<()> {
        let (c, r, t) = (&mut m.cpu, &mut m.residual, &mut m.timing);
        fields!(self, c.tlb_entries, c.gprs, c.hi, c.lo, c.physical_fgrs);
        const FCC0: u32 = 1 << 23;
        let cond = self.value(c.fcsr & FCC0 != 0)?;
        let fcsr = self.value(c.fcsr & !FCC0)?;
        c.fcsr = fcsr | (u32::from(cond) << 23);
        fields!(self, c.ll_bit, r.cpu_context_count, r.cpu_context_compare);
        self.require(false)?; // Count write
        self.require(false)?; // Compare write
        fields!(
            self,
            c.cop0_cond,
            c.cop0_status,
            c.cop0_cause,
            c.cop0_epc,
            c.cop0_error_epc,
            c.cop0_badvaddr,
            c.cop0_context,
            c.cop0_xcontext,
            c.cop0_index,
            c.cop0_entry_lo0,
            c.cop0_entry_lo1,
            c.cop0_page_mask,
            c.cop0_wired,
            c.cop0_entry_hi,
            c.cop0_random_phase,
            c.cop0_watch_lo,
            c.cop0_watch_hi,
            c.cop0_config,
            c.cop0_tag_lo,
            c.cop0_ll_addr,
            c.cop0_perr,
            c.cop0_write_latch,
            c.cop2_latch,
            c.wide_pc,
            r.os_interrupt_mask,
            r.thread_return_pc,
            c.pc,
            r.shared_tlb
        );
        self.name(&mut t.clock)?;
        self.require(ICACHE_LINES as u64)?;
        self.field(&mut t.icache_tags)?;
        self.require(DCACHE_LINES as u64)?;
        fields!(self, t.dcache_tags, t.predecessor);
        self.require(false) // exact primary caches
    }

    fn executor(&mut self, m: &mut Machine, media: &mut InGameSaves, thread: u32) -> Result<()> {
        let (c, r) = (&mut m.clocks, &mut m.residual);
        let id = |reference| (reference == SoleThreadRef::SoleThread).then_some(thread);
        let continuing = self.value(id(r.continuing))?;
        self.field(&mut r.continuing_interrupts_masked)?;
        let resumed = self.value(id(r.last_resumed_thread))?;
        fields!(
            self,
            c.sim_time,
            r.os_time_bias,
            c.cp0_count,
            c.cp0_count_phase,
            c.cp0_compare,
            c.cp0_timer_pending
        );
        let sole = self.value(thread)?;
        let reference = |id| match id {
            None => Ok(SoleThreadRef::None),
            Some(t) if t == sole => Ok(SoleThreadRef::SoleThread),
            _ => Err(Damaged),
        };
        r.continuing = reference(continuing)?;
        r.last_resumed_thread = reference(resumed)?;
        fields!(self, r.rcp_interrupt_mask, r.vi_manager, r.retrace);
        for port in &mut m.ports.ports {
            let a = &mut port.accessory;
            let tag: u8 = match a.state {
                PortState::StandardControllerNoPak => 0,
                PortState::StandardControllerControllerPak => 1,
                PortState::StandardControllerRumblePak => 2,
                PortState::Absent => 5,
            };
            a.state = match self.value(tag)? {
                0 => PortState::StandardControllerNoPak,
                1 => PortState::StandardControllerControllerPak,
                2 => PortState::StandardControllerRumblePak,
                5 => PortState::Absent,
                _ => return Err(Damaged),
            };
            fields!(self, a.link, a.unlocked, a.motor_on);
        }
        for (port, image) in m.ports.ports.iter_mut().zip(&mut media.controller_paks) {
            self.field(&mut port.pak)?;
            let mounted = match port.accessory.link {
                AccessoryLink::Removed { insert, .. } => insert == SwapAccessory::ControllerPak,
                _ => port.accessory.state == PortState::StandardControllerControllerPak,
            };
            if port.pak.is_some() != mounted {
                return Err(Damaged);
            }
            if let Some(pak) = port.pak {
                self.raw(
                    image.get_or_insert_with(Vec::new),
                    usize::from(pak.bank_count) * 32768,
                )?;
            } else if image.is_some() {
                return Err(Damaged);
            }
        }
        Ok(())
    }

    fn fabric(&mut self, m: &mut Machine, media: &mut InGameSaves) -> Result<()> {
        let (p, r) = (&mut m.rcp, &mut m.residual);
        self.require(m.clocks.sim_time)?;
        fields!(self, p.pi_dram_addr, p.pi_cart_addr, p.pi_status);
        if self.value(false)? {
            let _word = self.value(0u32)?;
            if self.value(0u64)? > m.clocks.sim_time {
                return Err(Damaged);
            }
        }
        fields!(
            self,
            p.mi_pending,
            p.mi_mask,
            r.mi_interrupt_occurrences,
            p.pi_domain1,
            p.pi_domain2
        );
        self.require(false)?; // PI DMA
        fields!(
            self,
            r.completed_rom_to_rdram_dmas,
            p.ai_dram_addr,
            p.ai_control,
            p.ai_dacrate,
            p.ai_bitrate,
            p.current_ai,
            p.queued_ai,
            p.ai_dma_address_carry,
            r.next_ai_dma_id,
            p.dpc
        );
        self.require(false)?; // stalled DPC
        self.require(0u64)?; // retirements
        self.require(0u64)?; // publications, including redeemed tokens
        fields!(
            self,
            p.si_dram_addr,
            p.diagnostics,
            p.si_word_addr,
            p.si_word_data,
            p.si_dma_error
        );
        self.require(false)?; // SI DMA
        fields!(
            self,
            p.pif_ram,
            p.joybus_frame_configured,
            p.dmem,
            p.imem,
            r.imem_generation,
            p.sp_mem_addr,
            p.sp_dram_addr,
            p.sp_dma_readback,
            p.sp_status,
            p.sp_pc,
            p.sp_semaphore
        );
        self.require(false)?; // active SP DMA
        self.require(false)?; // queued SP DMA
        fields!(
            self,
            p.vi_registers,
            p.tv_type,
            p.vi_field_interval,
            p.vi_epoch,
            r.pending_vi
        );
        self.require(false)?; // SP completion
        fields!(self, r.sp_yield_response, r.sp_full_sync);
        self.require(false)?; // DP completion
        let count = self.count(r.events.as_slice().len(), MAX_SCHEDULED_EVENTS)?;
        match self {
            Self::Read(reader) => {
                for _ in 0..count {
                    let at = u64::decode(reader)?;
                    let sequence = u64::decode(reader)?;
                    let tag = u8::decode(reader)?;
                    let token = u64::decode(reader)?;
                    let event = match tag {
                        1 => QuietDeviceEvent::Ai { token },
                        5 => QuietDeviceEvent::Vi { token },
                        _ => return Err(Damaged),
                    };
                    r.events.try_push(ScheduledEventEntry {
                        at,
                        sequence,
                        event,
                    })?;
                }
            }
            Self::Write(writer) => {
                for e in r.events.as_slice() {
                    writer.write_u64(e.at);
                    writer.write_u64(e.sequence);
                    let (tag, token) = match e.event {
                        QuietDeviceEvent::Ai { token } => (1, token),
                        QuietDeviceEvent::Vi { token } => (5, token),
                    };
                    writer.write_u8(tag);
                    writer.write_u64(token);
                }
            }
        }
        self.field(&mut r.next_event_sequence)?;
        if self.value(media.cartridge.is_some())? {
            let save = media.cartridge.get_or_insert_with(Vec::new);
            self.bytes(save, 131072)?;
            m.cart.chip_kind = match save.len() {
                512 => CartridgeChipKind::Eeprom4k,
                2048 => CartridgeChipKind::Eeprom16k,
                32768 => CartridgeChipKind::Sram256k,
                131072 => CartridgeChipKind::Flash1m,
                _ => return Err(Damaged),
            };
        }
        fields!(self, p.pi_buffer, p.pi_bus_latch);
        self.require(false) // pending EEPROM write
    }

    fn host(&mut self, m: &mut Machine) -> Result<()> {
        self.require(0u64)?; // host PI completions
        self.require(false)?; // host SI completion
        let r = &mut m.residual;
        fields!(
            self,
            r.controller_manager,
            r.ai_next_buffer_bug_flag,
            r.pending_vi_mode,
            r.active_vi_mode,
            r.pending_vi_control,
            r.pending_vi_x_scale_bits,
            r.pending_vi_y_scale_bits,
            r.active_vi_x_scale_bits,
            r.active_vi_y_scale_bits
        );
        let count = self.count(r.rsp_boot_images.as_slice().len(), MAX_RSP_BOOT_IMAGES)?;
        match self {
            Self::Read(reader) => {
                for _ in 0..count {
                    let key = u32::decode(reader)?;
                    let len = u64::decode(reader)?;
                    if len > u64::from(MAX_RSP_BOOT_IMAGE_BYTES) {
                        return Err(Damaged);
                    }
                    let bytes = BoundedBytes::try_from_vec(
                        reader.take(len as usize, "RSP boot")?.to_vec(),
                    )?;
                    r.rsp_boot_images
                        .try_push(RspBootImageEntry { key, bytes })?;
                }
            }
            Self::Write(writer) => {
                for entry in r.rsp_boot_images.as_slice() {
                    writer.write_u32(entry.key);
                    writer.write_u64(entry.bytes.as_slice().len() as u64);
                    writer.write_raw(entry.bytes.as_slice());
                }
            }
        }
        fields!(
            self,
            r.loaded_rsp_task,
            r.next_rsp_task_admission_generation
        );
        self.records(&mut r.rsp_task_lineages)?;
        let tag = self.value(match m.rsp.interpreter {
            RspInterpreter::Reset => 0u8,
            RspInterpreter::Exact { .. } => 1,
            RspInterpreter::HleCompatibility { .. } => 2,
        })?;
        if tag != 0 {
            if matches!(self, Self::Read(_)) {
                let registers = Box::default();
                m.rsp.interpreter = match tag {
                    1 => RspInterpreter::Exact { registers },
                    2 => RspInterpreter::HleCompatibility { registers },
                    _ => return Err(Damaged),
                };
            }
            let (RspInterpreter::Exact { registers: s }
            | RspInterpreter::HleCompatibility { registers: s }) = &mut m.rsp.interpreter
            else {
                return Err(Damaged);
            };
            fields!(
                self,
                s.gprs,
                s.dma_dram_address,
                s.dma_mem_address,
                s.dma_current_dram_address,
                s.dma_current_mem_address,
                s.dma_current_length,
                s.jump_target
            );
            self.require(0u32)?; // resume address
            self.require(false)?; // resume delay
            self.field(&mut s.vu)?;
            self.field(r.rsp_overlay_registers.get_or_insert_with(Default::default))?;
            self.field(r.rsp_rdram_read_epoch.get_or_insert(0))?;
        }
        let f = &mut m.cart.flash;
        fields!(
            self,
            f.write_buffer,
            f.erase_complete,
            f.status,
            f.flash_type,
            f.flash_maker,
            r.flash_initialized
        );
        self.require(false)?; // pending flash operation
        fields!(
            self,
            f.mode,
            f.erase_setup,
            m.rcp.rdram_chips,
            r.guest_running_thread_global,
            r.guest_running_thread_global_mapped,
            r.deferred_dom2_probe,
            r.deferred_eeprom_probe
        );
        Ok(())
    }

    fn renderer(&mut self, m: &mut Machine) -> Result<()> {
        self.field(&mut m.rdp.renderer_present)?;
        if !m.rdp.renderer_present {
            return if m.hidden.memory_present {
                Err(Damaged)
            } else {
                Ok(())
            };
        }
        match self {
            Self::Read(reader) => {
                let len = u64::decode(reader)?;
                if len > MAX_MACHINE_PAYLOAD_BYTES as u64 {
                    return Err(Damaged);
                }
                let mut bytes = WireReader::new(reader.take(len as usize, "renderer")?);
                Transfer::Read(&mut bytes).renderer_fields(m)?;
                bytes.finish()?;
            }
            Self::Write(writer) => {
                let mut bytes = WireWriter::new();
                Transfer::Write(&mut bytes).renderer_fields(m)?;
                writer.write_u64(bytes.written_len() as u64);
                writer.write_raw(bytes.as_slice());
            }
        }
        Ok(())
    }

    fn renderer_fields(&mut self, m: &mut Machine) -> Result<()> {
        self.require(1u32)?; // public renderer_state_format
        let state = m.rdp.renderer.get_or_insert_with(|| {
            Box::new(RdpRendererState {
                other_mode_high: 0,
                other_mode_low: 0,
                color_image: None,
                z_image: None,
                fill_color: None,
                env_color: 0,
                prim_color: PrimColor::default(),
                blend_color: 0,
                fog_color: 0,
                convert: None,
                key_r: None,
                key_gb: None,
                prim_depth: None,
                combine_low: 0,
                combine_high: 0,
                scissor: None,
                texture_image: None,
                tiles: [TileKeptState::default(); 8],
                tmem_bytes: FixedBytes::zeroed(),
            })
        });
        let extra = m
            .residual
            .renderer_residual
            .get_or_insert_with(Box::default);
        fields!(self, state.other_mode_high, state.other_mode_low);
        self.field(&mut state.color_image)?;
        fields!(
            self,
            state.z_image,
            state.fill_color,
            state.env_color,
            state.prim_color,
            state.blend_color,
            state.fog_color,
            state.convert,
            state.key_r,
            state.key_gb,
            state.prim_depth,
            state.combine_low,
            state.combine_high,
            state.scissor,
            state.texture_image
        );
        for (tile, epoch) in state.tiles.iter_mut().zip(&mut extra.tile_last_load_epochs) {
            self.field(tile)?;
            self.field(epoch)?;
        }
        fields!(self, extra.tmem_next_load_epoch, extra.tmem_armed_load_sync);
        self.records(&mut extra.target_rows)?;
        fields!(
            self,
            state.tmem_bytes,
            extra.tmem_valid,
            extra.tmem_last_load_epoch,
            m.hidden.memory_present
        );
        if m.hidden.memory_present {
            let memory = m.hidden.memory.get_or_insert_with(|| HiddenRdpMemory {
                layout_bytes: 0,
                coverage_pages: BoundedVec::default(),
            });
            self.field(&mut memory.layout_bytes)?;
            self.hidden(memory, extra)?;
        } else if !extra.depth_surfaces.as_slice().is_empty() {
            return Err(Damaged);
        }
        Ok(())
    }

    fn hidden(&mut self, memory: &mut HiddenRdpMemory, extra: &mut RendererResidual) -> Result<()> {
        let pages = self.count(
            memory.coverage_pages.as_slice().len(),
            MAX_HIDDEN_COVERAGE_PAGES,
        )?;
        match self {
            Self::Read(reader) => {
                for _ in 0..pages {
                    let page_index = u32::try_from(u64::decode(reader)?).map_err(|_| Damaged)?;
                    let slots = Box::decode(reader)?;
                    memory
                        .coverage_pages
                        .try_push(HiddenCoveragePage { page_index, slots })?;
                }
            }
            Self::Write(writer) => {
                for page in memory.coverage_pages.as_slice() {
                    writer.write_u64(u64::from(page.page_index));
                    page.slots.encode(writer);
                }
            }
        }
        let surfaces = self.count(extra.depth_surfaces.as_slice().len(), MAX_DEPTH_SURFACES)?;
        match self {
            Self::Read(reader) => {
                for _ in 0..surfaces {
                    let address = u32::decode(reader)?;
                    let width = u32::decode(reader)?;
                    let height = u32::decode(reader)?;
                    let pixels = u64::from(width) * u64::from(height);
                    if pixels > MAX_DEPTH_TOTAL_PIXELS || pixels * 4 > reader.remaining() as u64 {
                        return Err(Damaged);
                    }
                    let mut values = Vec::with_capacity(pixels as usize);
                    for _ in 0..pixels {
                        values.push(u32::decode(reader)?);
                    }
                    let packed_cells = BoundedVec::try_from_vec(values)?;
                    extra.depth_surfaces.try_push(DepthSurface {
                        address,
                        width,
                        height,
                        packed_cells,
                    })?;
                }
            }
            Self::Write(writer) => {
                for surface in extra.depth_surfaces.as_slice() {
                    writer.write_u32(surface.address);
                    writer.write_u32(surface.width);
                    writer.write_u32(surface.height);
                    for &cell in surface.packed_cells.as_slice() {
                        writer.write_u32(cell);
                    }
                }
            }
        }
        Ok(())
    }
}
