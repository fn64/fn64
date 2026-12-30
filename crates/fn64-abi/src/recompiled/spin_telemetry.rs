//! Opt-in diagnostic spin-PC and awaited-MMIO telemetry for diagnosing
//! `tight_cpu_spin` stalls and non-architectural guest faults.
//!
//! Disabled by default so normal execution pays a single thread-local `Cell`
//! check per dispatch slice / MMIO read. Captures no game bytes or ROM
//! identifiers and is never part of certified release authority.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};

const MAX_RECENT_SAMPLES: usize = 16;
const MAX_TRACKED_KEYS: usize = 4096;

/// Aggregated dispatch-slice entry hotspot (not per-instruction or per-block).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpinPcHotspot {
    pub pc: u32,
    pub hits: u64,
    pub instructions: u64,
    pub dynamic: bool,
}

/// Aggregated raw-MMIO read hotspot. `last_value` is populated only for
/// KSEG0/KSEG1 hardware control registers (`None` for unmapped reads and for
/// data-bearing windows like ROM, SRAM/Flash, PIF, SP DMEM/IMEM, or TLB space).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmioPollHotspot {
    pub vaddr: u32,
    pub name: &'static str,
    pub reads: u64,
    pub last_value: Option<u32>,
}

/// Recent raw-MMIO read sample (`value` follows the same redaction rule as
/// [`MmioPollHotspot::last_value`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmioPollSample {
    pub vaddr: u32,
    pub name: &'static str,
    pub value: Option<u32>,
}

/// One guest thread's last dispatch turn and last host call, keyed by the
/// executor's thread id (`None` outside a resumed coroutine). A turn is one
/// `record_pc_turn` site, so a unified dispatch slice can count several.
/// `last_host_target` and `last_host_resume_pc` are the target and
/// continuation supplied at the resolved host-call boundary, so for a thread
/// blocked in a host call the resume PC is the instruction it continues at.
/// `last_shim` names that call only when it went through the C-shim adapter
/// (`call_c`); typed Rust host helpers leave it `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadPcSample {
    pub thread: Option<fn64_runtime::ThreadId>,
    pub turns: u64,
    pub last_pc: Option<u32>,
    pub last_pc_dynamic: bool,
    pub host_calls: u64,
    pub last_host_target: Option<u32>,
    pub last_host_resume_pc: Option<u32>,
    pub last_shim: Option<&'static str>,
}

impl ThreadPcSample {
    const fn new(thread: Option<fn64_runtime::ThreadId>) -> Self {
        Self {
            thread,
            turns: 0,
            last_pc: None,
            last_pc_dynamic: false,
            host_calls: 0,
            last_host_target: None,
            last_host_resume_pc: None,
            last_shim: None,
        }
    }
}

/// Point-in-time diagnostic snapshot. `top_pcs` and `last_pcs` track
/// dispatch-slice entry PCs (`last_pcs` omits the static/dynamic lane flag).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpinTelemetrySnapshot {
    pub total_pc_turns: u64,
    pub total_pc_instructions: u64,
    pub dynamic_pc_turns: u64,
    pub dropped_pc_keys: u64,
    pub top_pcs: Vec<SpinPcHotspot>,
    pub last_pcs: Vec<u32>,
    pub total_mmio_reads: u64,
    pub dropped_mmio_keys: u64,
    pub top_mmio: Vec<MmioPollHotspot>,
    pub last_mmio: Vec<MmioPollSample>,
    pub threads: Vec<ThreadPcSample>,
}

impl SpinTelemetrySnapshot {
    /// Format a compact single-line summary suitable for panic or watchdog logs.
    pub fn format_compact(&self) -> String {
        let top_pcs: Vec<String> = self
            .top_pcs
            .iter()
            .take(8)
            .map(|h| {
                let lane = if h.dynamic { "dyn" } else { "aot" };
                format!("{:#010x}:{lane}:{}x({}i)", h.pc, h.hits, h.instructions)
            })
            .collect();
        let last_pcs: Vec<String> = self
            .last_pcs
            .iter()
            .rev()
            .take(8)
            .rev()
            .map(|pc| format!("{pc:#010x}"))
            .collect();
        let top_mmio: Vec<String> = self
            .top_mmio
            .iter()
            .take(8)
            .map(|h| match h.last_value {
                Some(v) => format!("{}({:#010x}):{}x={:#x}", h.name, h.vaddr, h.reads, v),
                None => format!("{}({:#010x}):{}x=None", h.name, h.vaddr, h.reads),
            })
            .collect();
        let last_mmio: Vec<String> = self
            .last_mmio
            .iter()
            .rev()
            .take(6)
            .rev()
            .map(|s| match s.value {
                Some(v) => format!("{}={:#x}", s.name, v),
                None => format!("{}=None", s.name),
            })
            .collect();
        format!(
            "turns={} dyn={} insns={} mmio_reads={} top_pcs=[{}] last_pcs=[{}] top_mmio=[{}] last_mmio=[{}]",
            self.total_pc_turns,
            self.dynamic_pc_turns,
            self.total_pc_instructions,
            self.total_mmio_reads,
            top_pcs.join(","),
            last_pcs.join(","),
            top_mmio.join(","),
            last_mmio.join(","),
        )
    }
}

#[derive(Default)]
struct SpinTelemetryState {
    total_pc_turns: u64,
    total_pc_instructions: u64,
    dynamic_pc_turns: u64,
    dropped_pc_keys: u64,
    pc_counts: BTreeMap<(u32, bool), (u64, u64)>,
    last_pcs: VecDeque<u32>,
    total_mmio_reads: u64,
    dropped_mmio_keys: u64,
    mmio_counts: BTreeMap<u32, (u64, Option<u32>)>,
    last_mmio: VecDeque<MmioPollSample>,
    threads: BTreeMap<Option<fn64_runtime::ThreadId>, ThreadPcSample>,
}

impl SpinTelemetryState {
    fn thread_sample(&mut self) -> &mut ThreadPcSample {
        let thread = crate::ACTIVE_THREAD_ID.with(Cell::get);
        self.threads
            .entry(thread)
            .or_insert_with(|| ThreadPcSample::new(thread))
    }
}

impl SpinTelemetryState {
    fn clear(&mut self) {
        self.total_pc_turns = 0;
        self.total_pc_instructions = 0;
        self.dynamic_pc_turns = 0;
        self.dropped_pc_keys = 0;
        self.pc_counts.clear();
        self.last_pcs.clear();
        self.total_mmio_reads = 0;
        self.dropped_mmio_keys = 0;
        self.mmio_counts.clear();
        self.last_mmio.clear();
        self.threads.clear();
    }
}

thread_local! {
    static SPIN_TELEMETRY_ENABLED: Cell<bool> = const { Cell::new(false) };
    static SPIN_TELEMETRY_STATE: RefCell<SpinTelemetryState> = RefCell::new(SpinTelemetryState::default());
}

/// Enable or disable spin-PC and awaited-MMIO telemetry on the current thread.
pub fn set_spin_telemetry_enabled(enabled: bool) {
    SPIN_TELEMETRY_ENABLED.with(|flag| flag.set(enabled));
}

/// Return whether spin-PC and awaited-MMIO telemetry is enabled on the current thread.
pub fn spin_telemetry_enabled() -> bool {
    SPIN_TELEMETRY_ENABLED.with(Cell::get)
}

/// Clear accumulated spin-PC and awaited-MMIO counters without changing enablement.
pub fn reset_spin_telemetry() {
    SPIN_TELEMETRY_STATE.with(|state| state.borrow_mut().clear());
}

pub(crate) fn reset_for_session() {
    SPIN_TELEMETRY_ENABLED.with(|flag| flag.set(false));
    SPIN_TELEMETRY_STATE.with(|state| state.borrow_mut().clear());
}

/// Identify standard N64 RCP / PIF / PI physical MMIO registers from a 32-bit
/// KSEG0/KSEG1 virtual address for human-readable diagnostic summaries.
pub fn rcp_mmio_register_name(vaddr: u32) -> &'static str {
    if !(0x8000_0000..=0xBFFF_FFFF).contains(&vaddr) {
        return "TLB_MMIO";
    }
    let phys = vaddr & 0x1FFF_FFFF;
    match phys {
        0x03F0_0000..=0x03FF_FFFF => "RDRAM_REG",
        0x0400_0000..=0x0400_0FFF => "SP_DMEM",
        0x0400_1000..=0x0400_1FFF => "SP_IMEM",
        0x0404_0000 => "SP_MEM_ADDR_REG",
        0x0404_0004 => "SP_DRAM_ADDR_REG",
        0x0404_0008 => "SP_RD_LEN_REG",
        0x0404_000C => "SP_WR_LEN_REG",
        0x0404_0010 => "SP_STATUS_REG",
        0x0404_0014 => "SP_DMA_FULL_REG",
        0x0404_0018 => "SP_DMA_BUSY_REG",
        0x0404_001C => "SP_SEMAPHORE_REG",
        0x0408_0000 => "SP_PC_REG",
        0x0408_0004 => "SP_IBIST_REG",
        0x0410_0000 => "DPC_START_REG",
        0x0410_0004 => "DPC_END_REG",
        0x0410_0008 => "DPC_CURRENT_REG",
        0x0410_000C => "DPC_STATUS_REG",
        0x0410_0010 => "DPC_CLOCK_REG",
        0x0410_0014 => "DPC_BUFBUSY_REG",
        0x0410_0018 => "DPC_PIPEBUSY_REG",
        0x0410_001C => "DPC_TMEM_REG",
        0x0420_0000..=0x0420_000F => "DPS_REG",
        0x0430_0000 => "MI_MODE_REG",
        0x0430_0004 => "MI_VERSION_REG",
        0x0430_0008 => "MI_INTR_REG",
        0x0430_000C => "MI_INTR_MASK_REG",
        0x0440_0000 => "VI_STATUS_REG",
        0x0440_0004 => "VI_ORIGIN_REG",
        0x0440_0008 => "VI_WIDTH_REG",
        0x0440_000C => "VI_INTR_REG",
        0x0440_0010 => "VI_CURRENT_REG",
        0x0440_0014 => "VI_BURST_REG",
        0x0440_0018 => "VI_V_SYNC_REG",
        0x0440_001C => "VI_H_SYNC_REG",
        0x0440_0020..=0x0440_002F => "VI_TIMING_REG",
        0x0440_0030..=0x0440_0037 => "VI_SCALE_REG",
        0x0450_0000 => "AI_DRAM_ADDR_REG",
        0x0450_0004 => "AI_LEN_REG",
        0x0450_0008 => "AI_CONTROL_REG",
        0x0450_000C => "AI_STATUS_REG",
        0x0450_0010 => "AI_DACRATE_REG",
        0x0450_0014 => "AI_BITRATE_REG",
        0x0460_0000 => "PI_DRAM_ADDR_REG",
        0x0460_0004 => "PI_CART_ADDR_REG",
        0x0460_0008 => "PI_RD_LEN_REG",
        0x0460_000C => "PI_WR_LEN_REG",
        0x0460_0010 => "PI_STATUS_REG",
        0x0460_0014..=0x0460_0033 => "PI_BSD_DOM_REG",
        0x0470_0000..=0x0470_001F => "RI_REG",
        0x0480_0000 => "SI_DRAM_ADDR_REG",
        0x0480_0004 => "SI_PIF_ADDR_RD64B_REG",
        0x0480_0010 => "SI_PIF_ADDR_WR64B_REG",
        0x0480_0018 => "SI_STATUS_REG",
        0x0500_0000..=0x05FF_FFFF => "DD_ASIC_REG",
        0x0600_0000..=0x07FF_FFFF => "DD_ROM",
        0x0800_0000..=0x0FFF_FFFF => "PI_DOM2_ADDR2",
        0x1000_0000..=0x1FBF_FFFF => "CART_ROM",
        0x1FC0_0000..=0x1FC0_07BF => "PIF_ROM",
        0x1FC0_07C0..=0x1FC0_07FF => "PIF_RAM",
        _ => "MMIO_OTHER",
    }
}

/// Only KSEG0/KSEG1 hardware control registers may retain their 32-bit read
/// word; data-bearing windows (cartridge/DD ROM, PI domain-2 SRAM/Flash, PIF
/// ROM/RAM, SP DMEM/IMEM, and TLB/other addresses) redact values to `None` so
/// telemetry never captures game bytes.
fn mmio_value_is_hardware_register(vaddr: u32) -> bool {
    if !(0x8000_0000..=0xBFFF_FFFF).contains(&vaddr) {
        return false;
    }
    let phys = vaddr & 0x1FFF_FFFF;
    matches!(
        phys,
        0x03F0_0000..=0x03FF_FFFF
            | 0x0404_0000..=0x0408_FFFF
            | 0x0410_0000..=0x048F_FFFF
            | 0x0500_0000..=0x05FF_FFFF
    )
}

#[cfg(all(feature = "dynamic-mapped-runtime", not(feature = "turn-check")))]
#[inline(always)]
pub(crate) fn enabled() -> bool {
    SPIN_TELEMETRY_ENABLED.with(Cell::get)
}

#[inline(always)]
pub(crate) fn record_pc_turn(pc: u32, instructions: u32, dynamic: bool) {
    if !SPIN_TELEMETRY_ENABLED.with(Cell::get) {
        return;
    }
    record_pc_turn_slow(pc, instructions, dynamic);
}

#[cold]
#[inline(never)]
fn record_pc_turn_slow(pc: u32, instructions: u32, dynamic: bool) {
    SPIN_TELEMETRY_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.total_pc_turns = st.total_pc_turns.saturating_add(1);
        st.total_pc_instructions = st
            .total_pc_instructions
            .saturating_add(u64::from(instructions));
        if dynamic {
            st.dynamic_pc_turns = st.dynamic_pc_turns.saturating_add(1);
        }
        let key = (pc, dynamic);
        if let Some(entry) = st.pc_counts.get_mut(&key) {
            entry.0 = entry.0.saturating_add(1);
            entry.1 = entry.1.saturating_add(u64::from(instructions));
        } else if st.pc_counts.len() < MAX_TRACKED_KEYS {
            st.pc_counts.insert(key, (1, u64::from(instructions)));
        } else {
            st.dropped_pc_keys = st.dropped_pc_keys.saturating_add(1);
        }
        if st.last_pcs.len() == MAX_RECENT_SAMPLES {
            st.last_pcs.pop_front();
        }
        st.last_pcs.push_back(pc);
        let sample = st.thread_sample();
        sample.turns = sample.turns.saturating_add(1);
        sample.last_pc = Some(pc);
        sample.last_pc_dynamic = dynamic;
    });
}

#[inline]
pub(crate) fn record_host_call(target: u32, resume_pc: u32) {
    if !SPIN_TELEMETRY_ENABLED.with(Cell::get) {
        return;
    }
    SPIN_TELEMETRY_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let sample = st.thread_sample();
        sample.host_calls = sample.host_calls.saturating_add(1);
        sample.last_host_target = Some(target);
        sample.last_host_resume_pc = Some(resume_pc);
        sample.last_shim = None;
    });
}

#[inline]
pub(crate) fn record_shim_name(name: &'static str) {
    if !SPIN_TELEMETRY_ENABLED.with(Cell::get) {
        return;
    }
    SPIN_TELEMETRY_STATE.with(|cell| cell.borrow_mut().thread_sample().last_shim = Some(name));
}

#[inline]
pub(crate) fn record_mmio_read(vaddr: u32, value: Option<u32>) {
    if !SPIN_TELEMETRY_ENABLED.with(Cell::get) {
        return;
    }
    let sanitized_value = if mmio_value_is_hardware_register(vaddr) {
        value
    } else {
        None
    };
    SPIN_TELEMETRY_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.total_mmio_reads = st.total_mmio_reads.saturating_add(1);
        if let Some(entry) = st.mmio_counts.get_mut(&vaddr) {
            entry.0 = entry.0.saturating_add(1);
            entry.1 = sanitized_value;
        } else if st.mmio_counts.len() < MAX_TRACKED_KEYS {
            st.mmio_counts.insert(vaddr, (1, sanitized_value));
        } else {
            st.dropped_mmio_keys = st.dropped_mmio_keys.saturating_add(1);
        }
        if st.last_mmio.len() == MAX_RECENT_SAMPLES {
            st.last_mmio.pop_front();
        }
        st.last_mmio.push_back(MmioPollSample {
            vaddr,
            name: rcp_mmio_register_name(vaddr),
            value: sanitized_value,
        });
    });
}

/// Snapshot accumulated spin-PC hotspots and awaited-MMIO poll counts.
pub fn copy_spin_telemetry_snapshot() -> SpinTelemetrySnapshot {
    SPIN_TELEMETRY_STATE.with(|cell| {
        let st = cell.borrow();
        let mut top_pcs: Vec<SpinPcHotspot> = st
            .pc_counts
            .iter()
            .map(|(&(pc, dynamic), &(hits, instructions))| SpinPcHotspot {
                pc,
                hits,
                instructions,
                dynamic,
            })
            .collect();
        top_pcs.sort_by(|a, b| {
            b.instructions
                .cmp(&a.instructions)
                .then_with(|| b.hits.cmp(&a.hits))
                .then_with(|| a.pc.cmp(&b.pc))
        });
        top_pcs.truncate(MAX_RECENT_SAMPLES);

        let mut top_mmio: Vec<MmioPollHotspot> = st
            .mmio_counts
            .iter()
            .map(|(&vaddr, &(reads, last_value))| MmioPollHotspot {
                vaddr,
                name: rcp_mmio_register_name(vaddr),
                reads,
                last_value,
            })
            .collect();
        top_mmio.sort_by(|a, b| b.reads.cmp(&a.reads).then_with(|| a.vaddr.cmp(&b.vaddr)));
        top_mmio.truncate(MAX_RECENT_SAMPLES);

        SpinTelemetrySnapshot {
            total_pc_turns: st.total_pc_turns,
            total_pc_instructions: st.total_pc_instructions,
            dynamic_pc_turns: st.dynamic_pc_turns,
            dropped_pc_keys: st.dropped_pc_keys,
            top_pcs,
            last_pcs: st.last_pcs.iter().copied().collect(),
            total_mmio_reads: st.total_mmio_reads,
            dropped_mmio_keys: st.dropped_mmio_keys,
            top_mmio,
            last_mmio: st.last_mmio.iter().copied().collect(),
            threads: st.threads.values().copied().collect(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_by_default_records_nothing_and_enabled_tracks_pcs_and_mmio() {
        reset_for_session();
        assert!(!spin_telemetry_enabled());

        record_pc_turn(0x8000_0400, 12, false);
        record_mmio_read(0xA404_0010, Some(0x1));
        let empty = copy_spin_telemetry_snapshot();
        assert_eq!(empty.total_pc_turns, 0);
        assert_eq!(empty.total_mmio_reads, 0);
        assert!(empty.top_pcs.is_empty());
        assert!(empty.top_mmio.is_empty());

        set_spin_telemetry_enabled(true);
        assert!(spin_telemetry_enabled());

        record_pc_turn(0x8000_0400, 10, false);
        record_pc_turn(0x8000_0420, 50, true);
        record_pc_turn(0x8000_0420, 40, true);
        record_mmio_read(0xA404_0010, Some(0x1));
        record_mmio_read(0xA404_0010, Some(0x3));
        record_mmio_read(0xA460_0010, Some(0x0));

        let snap = copy_spin_telemetry_snapshot();
        assert_eq!(snap.total_pc_turns, 3);
        assert_eq!(snap.dynamic_pc_turns, 2);
        assert_eq!(snap.total_pc_instructions, 100);
        assert_eq!(snap.top_pcs[0].pc, 0x8000_0420);
        assert_eq!(snap.top_pcs[0].hits, 2);
        assert_eq!(snap.top_pcs[0].instructions, 90);
        assert!(snap.top_pcs[0].dynamic);
        assert_eq!(snap.last_pcs, vec![0x8000_0400, 0x8000_0420, 0x8000_0420]);

        assert_eq!(snap.total_mmio_reads, 3);
        assert_eq!(snap.top_mmio[0].vaddr, 0xA404_0010);
        assert_eq!(snap.top_mmio[0].name, "SP_STATUS_REG");
        assert_eq!(snap.top_mmio[0].reads, 2);
        assert_eq!(snap.top_mmio[0].last_value, Some(0x3));
        assert_eq!(snap.top_mmio[1].name, "PI_STATUS_REG");

        let compact = snap.format_compact();
        assert!(compact.contains("0x80000420:dyn:2x(90i)"), "{compact}");
        assert!(compact.contains("SP_STATUS_REG(0xa4040010):2x=0x3"), "{compact}");
        assert!(compact.contains("PI_STATUS_REG(0xa4600010):1x=0x0"), "{compact}");

        reset_spin_telemetry();
        let cleared = copy_spin_telemetry_snapshot();
        assert_eq!(cleared.total_pc_turns, 0);
        assert_eq!(cleared.total_mmio_reads, 0);
        assert!(spin_telemetry_enabled());

        reset_for_session();
        assert!(!spin_telemetry_enabled());
    }

    #[test]
    fn rcp_register_names_cover_common_wait_loop_addresses() {
        assert_eq!(rcp_mmio_register_name(0xA404_0010), "SP_STATUS_REG");
        assert_eq!(rcp_mmio_register_name(0xA410_000C), "DPC_STATUS_REG");
        assert_eq!(rcp_mmio_register_name(0xA430_0008), "MI_INTR_REG");
        assert_eq!(rcp_mmio_register_name(0xA440_0010), "VI_CURRENT_REG");
        assert_eq!(rcp_mmio_register_name(0xA450_000C), "AI_STATUS_REG");
        assert_eq!(rcp_mmio_register_name(0xA460_0010), "PI_STATUS_REG");
        assert_eq!(rcp_mmio_register_name(0xA480_0018), "SI_STATUS_REG");
        assert_eq!(rcp_mmio_register_name(0xBFC0_07FC), "PIF_RAM");
    }

    #[test]
    fn raw_mmio_read_records_into_spin_telemetry_only_when_enabled() {
        reset_for_session();
        let _ = crate::pi::read_raw_mmio_word(0xFFFF_FFFF_A404_0010);
        assert_eq!(copy_spin_telemetry_snapshot().total_mmio_reads, 0);

        set_spin_telemetry_enabled(true);
        let sp = crate::pi::read_raw_mmio_word(0xFFFF_FFFF_A404_0010);
        let pi = crate::pi::read_raw_mmio_word(0xFFFF_FFFF_A460_0010);
        let snap = copy_spin_telemetry_snapshot();
        assert_eq!(snap.total_mmio_reads, 2);
        assert!(snap
            .top_mmio
            .iter()
            .any(|h| h.name == "SP_STATUS_REG" && h.vaddr == 0xA404_0010 && h.last_value == sp));
        assert!(snap
            .top_mmio
            .iter()
            .any(|h| h.name == "PI_STATUS_REG" && h.vaddr == 0xA460_0010 && h.last_value == pi));
        reset_for_session();
    }

    #[test]
    fn redacts_values_for_rom_pif_sram_sp_mem_and_tlb_windows() {
        reset_for_session();
        set_spin_telemetry_enabled(true);

        let sentinel = 0xDEAD_BEEFu32;
        let redacted_addrs = [
            (0xB000_0000, "CART_ROM"),
            (0xA600_0000, "DD_ROM"),
            (0xA800_0000, "PI_DOM2_ADDR2"),
            (0xBFC0_0000, "PIF_ROM"),
            (0xBFC0_07FC, "PIF_RAM"),
            (0xA400_0000, "SP_DMEM"),
            (0xA400_1000, "SP_IMEM"),
            (0x0404_0010, "TLB_MMIO"),
        ];
        for (addr, expected_name) in redacted_addrs {
            assert_eq!(rcp_mmio_register_name(addr), expected_name);
            record_mmio_read(addr, Some(sentinel));
        }
        record_mmio_read(0xA408_0004, Some(0x1234));
        record_mmio_read(0xA420_0000, Some(0x5678));
        record_mmio_read(0xA440_0030, Some(0x0200));

        let snap = copy_spin_telemetry_snapshot();
        assert_eq!(snap.total_mmio_reads, redacted_addrs.len() as u64 + 3);
        for (addr, expected_name) in redacted_addrs {
            let entry = snap
                .top_mmio
                .iter()
                .find(|h| h.vaddr == addr)
                .unwrap_or_else(|| panic!("missing redacted address {addr:#010x}"));
            assert_eq!(entry.name, expected_name);
            assert_eq!(entry.reads, 1);
            assert_eq!(
                entry.last_value, None,
                "data window {expected_name} ({addr:#010x}) must redact read word"
            );
        }
        assert!(snap
            .top_mmio
            .iter()
            .any(|h| h.name == "SP_IBIST_REG" && h.last_value == Some(0x1234)));
        assert!(snap
            .top_mmio
            .iter()
            .any(|h| h.name == "DPS_REG" && h.last_value == Some(0x5678)));
        assert!(snap
            .top_mmio
            .iter()
            .any(|h| h.name == "VI_SCALE_REG" && h.last_value == Some(0x0200)));

        let compact = snap.format_compact();
        assert!(
            !compact.contains("deadbeef"),
            "redacted data word leaked into compact summary: {compact}"
        );
        reset_for_session();
    }

    #[test]
    fn per_thread_samples_keep_the_last_turn_and_host_call() {
        reset_for_session();
        let previous = crate::ACTIVE_THREAD_ID.with(|cell| cell.replace(None));
        record_host_call(0x8000_4000, 0x8000_1008);
        record_shim_name("osRecvMesg_recomp");
        assert!(copy_spin_telemetry_snapshot().threads.is_empty());

        set_spin_telemetry_enabled(true);
        record_pc_turn(0x8000_0100, 4, false);
        crate::ACTIVE_THREAD_ID.with(|cell| cell.set(Some(7)));
        record_pc_turn(0x8000_0200, 4, false);
        record_host_call(0x8000_4000, 0x8000_0218);
        record_shim_name("osRecvMesg_recomp");
        record_pc_turn(0x8000_0300, 4, true);
        record_host_call(0x8000_5000, 0x8000_0318);
        crate::ACTIVE_THREAD_ID.with(|cell| cell.set(previous));

        let threads = copy_spin_telemetry_snapshot().threads;
        reset_for_session();
        assert_eq!(
            threads,
            vec![
                ThreadPcSample {
                    thread: None,
                    turns: 1,
                    last_pc: Some(0x8000_0100),
                    last_pc_dynamic: false,
                    host_calls: 0,
                    last_host_target: None,
                    last_host_resume_pc: None,
                    last_shim: None,
                },
                ThreadPcSample {
                    thread: Some(7),
                    turns: 2,
                    last_pc: Some(0x8000_0300),
                    last_pc_dynamic: true,
                    host_calls: 2,
                    last_host_target: Some(0x8000_5000),
                    last_host_resume_pc: Some(0x8000_0318),
                    last_shim: None,
                },
            ],
            "a typed host call clears the previous call's shim name"
        );
        assert!(copy_spin_telemetry_snapshot().threads.is_empty());
    }
}
