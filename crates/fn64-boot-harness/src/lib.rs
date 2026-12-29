//! Shared boot seam for the headless examples and `fn64-shell`.
//!
//! The generated-C lane presents one process-global section table through
//! `bridge/section_bridge.c`. This crate owns that bridge's Rust callback,
//! batches its per-function records into `fn64-abi` sections, exposes the
//! generated entry point, and allocates the one ABI-visible RDRAM buffer.
//! Game policy remains with each harness: which sections are resident,
//! controller input, save type, rendering, audio, and executor driving.

mod audio_output;
#[cfg(feature = "recomp-rs")]
mod boot_context;
pub mod controller_pak_file;
mod controller_ports;
pub mod field_replay;
pub mod pinned_dir;
pub mod save_file;

pub use audio_output::{
    pace_live_audio_output, wire_live_audio_output, LiveAudioOutput, LiveAudioPaceError,
};
#[cfg(feature = "recomp-rs")]
pub use boot_context::{load_boot_context, parse_boot_context, BootContextLoadError};
pub use controller_ports::{attach_controllers_for_driven_ports, sync_pif_ports};

#[cfg(test)]
#[path = "../build_support.rs"]
mod build_support;

#[path = "../native_program_identity.rs"]
mod native_program_identity;

pub use native_program_identity::native_program_archives_sha256;

use std::collections::HashMap;

pub use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;

pub use fn64_runtime::TvType;
pub use fn64_title::*;

/// Decision for a headless host that drains guest work between virtual VI
/// fields. The public libultra idle priority is the semantic boundary: one
/// idle-thread turn is observable, while a second consecutive turn means no
/// higher-priority guest work can run until the host injects time or an event.
/// On the issue clock an idle thread keeps the CPU and only an empty run queue
/// advances the field ([`fn64_abi::host_may_skip_idle_thread`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainDecision {
    Step,
    AdvanceField,
}

/// Result of advancing an idle headless host to the next authoritative device
/// deadline. A quiescent host may have to service several earlier DMA/RCP
/// completions before the exact VI edge becomes the next event; callers must
/// not infer a committed field from the control-flow branch that selected the
/// deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceAdvance {
    DeviceEvent { through_cycle: u64 },
    ViFields { retrace_ticks: std::num::NonZeroU32 },
}

/// Track one scheduling drain without coupling virtual time to recompilation
/// yield granularity.
#[derive(Debug, Default)]
pub struct GuestDrain {
    ran_idle_thread: bool,
}

impl GuestDrain {
    pub fn before_step(
        &self,
        next_priority: Option<fn64_runtime::Priority>,
        guest_thread_started: bool,
    ) -> DrainDecision {
        match next_priority {
            None => DrainDecision::AdvanceField,
            Some(priority)
                if fn64_abi::host_may_skip_idle_thread(priority, guest_thread_started)
                    && self.ran_idle_thread =>
            {
                DrainDecision::AdvanceField
            }
            Some(_) => DrainDecision::Step,
        }
    }

    pub fn record_step(&mut self, priority: fn64_runtime::Priority, guest_thread_started: bool) {
        if fn64_runtime::is_idle_drain_priority(priority, guest_thread_started) {
            self.ran_idle_thread = true;
        }
    }

    pub fn begin_field(&mut self) {
        self.ran_idle_thread = false;
    }

    /// Advance a quiescent guest to its next exact device event.
    ///
    /// The device fabric owns the VI schedule. In particular, translated
    /// instruction checkpoints can move the shared clock past a host-owned
    /// interval accumulator, and another device deadline can coincide with or
    /// precede the VI edge. Snapshotting [`fn64_abi::next_vi_deadline`] before
    /// the advance makes the returned `ViFields` an observation of that armed
    /// edge rather than a prediction from elapsed time.
    pub fn advance_to_next_device_event(&mut self) -> DeviceAdvance {
        assert_eq!(
            self.before_step(
                fn64_abi::next_runnable_priority(),
                fn64_abi::has_started_guest_thread(),
            ),
            DrainDecision::AdvanceField,
            "GuestDrain::advance_to_next_device_event requires a quiescent guest"
        );
        let current = fn64_abi::sim_time();
        let next_vi = fn64_abi::next_vi_deadline()
            .expect("GuestDrain::advance_to_next_device_event requires an armed VI field");
        let target = fn64_abi::next_device_deadline()
            .expect("GuestDrain::advance_to_next_device_event: armed VI has no device deadline");
        assert!(
            target <= next_vi,
            "GuestDrain::advance_to_next_device_event: earliest device deadline {target} skips armed VI edge {next_vi}"
        );

        // Instruction checkpoints advance executor time before this idle
        // pump. If the fabric's earliest event is consequently overdue,
        // commit every event through the already-observed executor cycle;
        // asking the shared clock to move back to the raw deadline would be
        // invalid, while advancing only one nominal field would leave older
        // hardware work uncommitted.
        let through_cycle = target.max(current);
        let advance = fn64_abi::advance_virtual_time(through_cycle);
        match advance.vi_retrace_ticks() {
            0 => {
                assert!(
                    through_cycle < next_vi,
                    "GuestDrain::advance_to_next_device_event: armed VI edge {next_vi} committed without a reported retrace"
                );
                assert_eq!(
                    fn64_abi::next_vi_deadline(),
                    Some(next_vi),
                    "GuestDrain::advance_to_next_device_event: non-VI event rescheduled the armed VI edge"
                );
                DeviceAdvance::DeviceEvent { through_cycle }
            }
            ticks => {
                assert!(
                    next_vi <= through_cycle,
                    "GuestDrain::advance_to_next_device_event: {ticks} VI retrace(s) reported before armed edge {next_vi} at catch-up cycle {through_cycle}"
                );
                let following_vi = fn64_abi::next_vi_deadline().expect(
                    "GuestDrain::advance_to_next_device_event: committed VI edge was not rescheduled",
                );
                assert!(
                    following_vi > through_cycle,
                    "GuestDrain::advance_to_next_device_event: committed VI schedule {following_vi} did not advance beyond catch-up cycle {through_cycle}"
                );
                self.begin_field();
                DeviceAdvance::ViFields {
                    retrace_ticks: std::num::NonZeroU32::new(ticks)
                        .expect("positive VI retrace branch"),
                }
            }
        }
    }
}

/// Length required by generated `MEM_*` accesses during boot.
pub const fn rdram_len() -> usize {
    let mmio_end = fn64_runtime::RDRAM_MMIO_WINDOW_END as usize;
    if DEFAULT_RDRAM_SIZE > mmio_end {
        DEFAULT_RDRAM_SIZE
    } else {
        mmio_end
    }
}

/// Allocate the process's single RDRAM buffer, including the sparse raw
/// MMIO/non-RDRAM window generated code can address directly, and seed the IPL-owned boot
/// globals that libultra/game initialization reads before any shim runs. The
/// ROM's IPL3 build selects the CIC-specific words.
pub fn new_rdram(tv_type: TvType, rom: &[u8]) -> Vec<u8> {
    fn64_abi::configure_tv_type(tv_type);
    let mut rdram = vec![0; rdram_len()];
    fn64_runtime::IplBootGlobals::cold(tv_type, fn64_runtime::Ipl3Build::identify(rom))
        .install(&mut rdram);
    rdram
}

/// Reproduce the IPL3 cartridge DMA that establishes the initial executable
/// image before `recomp_entrypoint` runs: one MiB from ROM `0x1000` to the
/// physical RDRAM destination selected by [`fn64_runtime::Ipl3Build::effective_boot_entry`]
/// (`0x400` for standard builds with header entry `0x8000_0400`, `0x480` for
/// CIC-7102). Translated CPU bodies do not need their own code bytes, but real
/// consumers such as `osSpTaskLoad` DMA rspboot from this resident image.
pub fn seed_ipl3_image(rdram: &mut [u8], rom: &[u8]) {
    const ROM_START: usize = 0x1000;
    const DEFAULT_BOOT_ENTRY: u32 = 0x8000_0400;
    const COPY_LEN: usize = 0x10_0000;
    let rom_end = ROM_START + COPY_LEN;
    assert!(
        rom.len() >= rom_end,
        "IPL3 initial DMA needs ROM bytes through {rom_end:#x}, got {:#x}",
        rom.len()
    );
    let header_entry = u32::from_be_bytes(rom[0x08..0x0c].try_into().expect("header entry"));
    let build = fn64_runtime::Ipl3Build::identify(rom);
    let effective_va = if (0x8000_0000..0xc000_0000).contains(&header_entry)
        || build == fn64_runtime::Ipl3Build::Cic7102
    {
        build.effective_boot_entry(header_entry)
    } else {
        DEFAULT_BOOT_ENTRY
    };
    let rdram_start = effective_va & 0x1fff_ffff;
    let rdram_end = rdram_start as usize + COPY_LEN;
    assert!(
        rdram.len() >= rdram_end,
        "IPL3 initial DMA needs RDRAM bytes through {rdram_end:#x}, got {:#x}",
        rdram.len()
    );
    fn64_runtime::RdramViewMut::from_storage(rdram).write_logical_bytes(
        fn64_runtime::RdramAddr::from_offset(rdram_start),
        &rom[ROM_START..rom_end],
    );
    if let Some(writeback) = fn64_abi::Ipl3RspWriteback::from_rom(rom) {
        writeback.install(rdram);
    }
}

/// Copy game-declared always-resident images from their ROM ranges into their
/// static RDRAM ranges. Harness policy chooses which registered sections are
/// resident; this function only enforces and performs that geometry.
pub fn seed_resident_sections(rdram: &mut [u8], rom: &[u8], sections: &[(u32, u32, u32)]) {
    let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
    let writeback = fn64_abi::Ipl3RspWriteback::from_rom(rom);
    for &(rom_addr, ram_addr, size) in sections {
        assert!(
            size != 0,
            "resident section at ROM {rom_addr:#010x} is empty"
        );
        let rom_start = rom_addr as usize;
        let rom_end = rom_start
            .checked_add(size as usize)
            .expect("resident section ROM range overflow");
        assert!(
            rom_end <= rom.len(),
            "resident section ROM range [{rom_start:#x}, {rom_end:#x}) exceeds ROM length {:#x}",
            rom.len()
        );
        let rdram_addr = fn64_runtime::RdramAddr::from_gpr(u64::from(ram_addr));
        let rdram_end = rdram_addr.offset() as usize + size as usize;
        assert!(
            rdram_end <= view.len(),
            "resident section RDRAM range [{:#x}, {rdram_end:#x}) exceeds allocation {:#x}",
            rdram_addr.offset(),
            view.len()
        );
        if let Some(writeback) = writeback {
            assert!(
                writeback.overlapping_row(rdram_addr.offset()..rdram_end as u32).is_none(),
                "resident section at {ram_addr:#x} overlaps IPL3 RSP writeback"
            );
        }
        view.write_logical_bytes(rdram_addr, &rom[rom_start..rom_end]);
    }
}

/// Entry points exported by a linked `bridge/section_bridge.c` and generated
/// `RecompiledFuncs` archive.
///
/// Passing these function pointers explicitly via [`register_linked_sections_with`]
/// keeps `fn64-boot-harness` free of unresolved `extern "C"` references when a
/// downstream crate (such as content-free `fn64-shell` on Windows MSVC) disables
/// the `c-bridge` feature because no C bridge is compiled into the binary.
#[derive(Clone, Copy)]
pub struct LinkedCBridge {
    pub register_all_sections: unsafe extern "C" fn(),
    pub num_sections: unsafe extern "C" fn() -> usize,
    pub register_section_local_funcs: unsafe extern "C" fn(),
}

#[cfg(feature = "c-bridge")]
#[allow(improper_ctypes)]
extern "C" {
    fn fn64_bridge_register_all_sections();
    fn fn64_bridge_num_sections() -> usize;
    fn fn64_bridge_register_section_local_funcs();
    fn recomp_entrypoint(rdram: *mut u8, ctx: *mut fn64_abi::RecompContext);
}

/// One section registered from the generated `section_table[]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisteredSection {
    pub source_index: usize,
    pub registry_index: fn64_runtime::SectionIndex,
    pub rom_addr: u32,
    pub ram_addr: u32,
    pub size: u32,
    pub function_count: usize,
}

/// Result of walking and registering one linked generated section table.
#[derive(Debug)]
pub struct SectionRegistration {
    reported_count: usize,
    sections: Vec<RegisteredSection>,
    section_local_count: usize,
}

impl SectionRegistration {
    /// Number of entries reported by the generated `section_table[]`.
    pub fn reported_count(&self) -> usize {
        self.reported_count
    }

    /// Registered sections, ordered by their generated table index.
    pub fn sections(&self) -> &[RegisteredSection] {
        &self.sections
    }

    /// Section-local (`static_<section>_<vram>`) bodies registered for
    /// execution evidence. Zero for a corpus N64Recomp emitted without any.
    pub fn section_local_count(&self) -> usize {
        self.section_local_count
    }

    /// Runtime registry index corresponding to a generated table index.
    pub fn registry_index(&self, source_index: usize) -> Option<fn64_runtime::SectionIndex> {
        self.sections
            .iter()
            .find(|section| section.source_index == source_index)
            .map(|section| section.registry_index)
    }
}

type SectionEntry = (u32, u32, u32, Vec<(u32, u32, fn64_abi::RecompFunc)>);

#[derive(Default)]
struct SectionBuilder {
    sections: HashMap<usize, SectionEntry>,
}

thread_local! {
    static SECTION_BUILDER: std::cell::RefCell<SectionBuilder> =
        std::cell::RefCell::new(SectionBuilder::default());
}

/// Receive one `(section, function)` pair from `bridge/section_bridge.c`.
///
/// The C bridge emits one callback per `FuncEntry`; `fn64-abi` accepts a
/// complete function list per section, so this process-global accumulator is
/// the single adapter between those contracts.
#[no_mangle]
extern "C" fn fn64_register_func(
    section_index: usize,
    rom_addr: u32,
    ram_addr: u32,
    size: u32,
    offset: u32,
    rom_size: u32,
    func: fn64_abi::RecompFunc,
) {
    SECTION_BUILDER.with(|cell| {
        let mut builder = cell.borrow_mut();
        let entry = builder
            .sections
            .entry(section_index)
            .or_insert_with(|| (rom_addr, ram_addr, size, Vec::new()));
        entry.3.push((offset, rom_size, func));
    });
}

// Count of section-local registrations received from the generated unit.
thread_local! {
    static SECTION_LOCAL_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Receive one section-local (`static_<section>_<vram>`) function from the
/// build-generated registration unit.
///
/// These bodies carry the execution observer but appear in no `FuncEntry`
/// table, so this is the only registration they get. See
/// `fn64_abi::register_section_local_function` for why they are registered for
/// execution evidence only and never published to `get_function`.
#[no_mangle]
extern "C" fn fn64_register_section_local_func(
    section_index: u32,
    link_vram: u32,
    func: fn64_abi::RecompFunc,
) {
    // SAFETY: the pointer names a file-scope generated `RECOMP_FUNC`
    // definition, valid for the process lifetime.
    unsafe { fn64_abi::register_section_local_function(section_index, link_vram, func) };
    SECTION_LOCAL_COUNT.with(|count| count.set(count.get() + 1));
}

/// Walk the linked generated section table via an explicit [`LinkedCBridge`]
/// and register every section with `fn64-abi` in generated-index order.
///
/// # Safety
/// The function pointers in `bridge` must come from a linked `section_bridge.c`
/// and generated section-local registration unit whose callbacks supply
/// process-lifetime `RECOMP_FUNC` pointers synchronously on the calling thread.
pub unsafe fn register_linked_sections_with(bridge: LinkedCBridge) -> SectionRegistration {
    SECTION_BUILDER.with(|cell| cell.borrow_mut().sections.clear());

    // SAFETY: caller guarantees `bridge` points to the linked C bridge, which
    // invokes `fn64_register_func` synchronously and reads `num_sections`.
    unsafe { (bridge.register_all_sections)() };
    // SAFETY: same contract as `register_all_sections` above.
    let reported_count = unsafe { (bridge.num_sections)() };

    let sections = SECTION_BUILDER.with(|cell| {
        let builder = cell.borrow();
        let mut keys: Vec<_> = builder.sections.keys().copied().collect();
        keys.sort_unstable();
        keys.into_iter()
            .map(|source_index| {
                let (rom_addr, ram_addr, size, funcs) = &builder.sections[&source_index];
                // SAFETY: every pointer came directly from a file-scope
                // generated FuncEntry and remains valid for the process.
                let registry_index =
                    unsafe { fn64_abi::register_section(*rom_addr, *ram_addr, *size, funcs) };
                RegisteredSection {
                    source_index,
                    registry_index,
                    rom_addr: *rom_addr,
                    ram_addr: *ram_addr,
                    size: *size,
                    function_count: funcs.len(),
                }
            })
            .collect()
    });

    // Section-local bodies are registered only AFTER their owning sections, so
    // the link-vram-to-offset conversion can read the registered geometry.
    SECTION_LOCAL_COUNT.with(|count| count.set(0));
    // SAFETY: caller guarantees `bridge.register_section_local_funcs` points to
    // the linked build-generated registration unit and invokes its callback
    // synchronously.
    unsafe { (bridge.register_section_local_funcs)() };
    let section_local_count = SECTION_LOCAL_COUNT.with(|count| count.get());

    SectionRegistration {
        reported_count,
        sections,
        section_local_count,
    }
}

/// Walk the linked generated section table and register every section with
/// `fn64-abi` in generated-index order.
///
/// This is safe for harness callers because the bundled C bridge obtains all
/// function pointers from file-scope generated `FuncEntry` definitions,
/// satisfying `fn64_abi::register_section`'s process-lifetime requirement.
#[cfg(feature = "c-bridge")]
pub fn register_linked_sections() -> SectionRegistration {
    // SAFETY: when `c-bridge` is enabled, the downstream harness links
    // `bridge/section_bridge.c` and the generated section-local registration
    // unit, supplying process-lifetime `RECOMP_FUNC` pointers synchronously.
    unsafe {
        register_linked_sections_with(LinkedCBridge {
            register_all_sections: fn64_bridge_register_all_sections,
            num_sections: fn64_bridge_num_sections,
            register_section_local_funcs: fn64_bridge_register_section_local_funcs,
        })
    }
}

/// The linked generated C boot entry point.
#[cfg(feature = "c-bridge")]
pub fn c_recomp_entrypoint() -> fn64_abi::RecompFunc {
    recomp_entrypoint
}

#[cfg(test)]
mod tests;
