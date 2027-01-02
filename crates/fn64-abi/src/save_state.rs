//! Whole-session save states for GuestKernel catalog sessions.
//!
//! Such a session has one coroutine, and it parks in a catalog runner between
//! dispatch slices. Everything the next slice reads is then in owners this
//! crate can reach, plus the runner's CPU context and pending exit, which
//! [`park`] lends to the host while the coroutine is suspended. So a state is
//! restored in place: no coroutine stack is saved or rebuilt.
//!
//! Host-kernel and linked-C sessions keep guest progress in native stacks and
//! are refused.

use super::*;
use crate::recompiled::{set_shared_tlb, shared_tlb, track_save_state_load, TlbEntries};
use crate::task_dispatch::{
    load_lle_poll, save_lle_poll, LoadedRspTask, RspTaskAdmissionGeneration, RspTaskLineage,
    SavedPollingTask, SavedRspInterpreter,
};
use fn64_cpu_runtime::primary_cache::{self, PrimaryCacheSnapshot};
use fn64_cpu_runtime::{
    BlockExit, ExecutionKey, GuestPc, RecompContext, RecompContextEvidenceSnapshotV1,
    TlbEntryRaw,
};
use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
use fn64_runtime::state_codec::{
    decode_state, encode_state, field_shape, StateBytes, StateCodec, StateDecodeError, StateReader,
};
use fn64_render::RdpWorkWalker;
use fn64_runtime::device::DeviceFabricState;
pub use fn64_runtime::device::SaveBlocker;
use fn64_runtime::executor::ExecutorState;
use fn64_runtime::{state_struct, MmioSpace};
use std::collections::HashMap;

/// Raise when the encoding of any saved owner changes. The test
/// `the_format_version_names_one_encoding` fails until you do.
/// Version 2 stores FR=0 pairs in the two halves of the even physical FPR.
/// Version 3 adds reserved RDP image format tags 5–7.
/// Version 4 records the accessory in each port.
/// Version 5 adds how far a swap of that accessory has got.
/// Version 6 stores Context, EPC and ErrorEPC in 64 bits, and adds LLAddr, PErr
/// and the last value written to COP0.
/// Version 7 adds the RDP drawing state and the policy that charges for it.
/// Version 8 adds the CPU clock and the last executed word.
/// Version 9 adds the COP2 latch.
/// Version 10 adds the CPU's wide PC, and 64-bit addresses in an open step.
/// Version 11 stores LLbit instead of an address and a width.
/// Version 12 stores what the SP DMA registers read as, instead of the last
/// lengths written.
/// Version 13 adds the counted wait of an RSP phase.
/// Version 14 adds the lines of an exact data cache, which play does not have.
/// Version 15 adds the words of an exact instruction cache.
/// Version 16 adds a pending RSP task's answer to a yield request and its FullSync.
/// Version 17 adds how far a PI transfer has got that lands block by block.
/// Version 18 adds the data tags used to time cached loads and stores in play.
/// Version 19 adds the 64-byte write payload staged at SI DramToPif admission.
/// Version 20 adds pending early DPC target-run publications to the device fabric.
/// Version 21 distinguishes raw BREAK and direct SI word transactions.
/// Version 22 records Rumble identification and paused AI progress.
/// Version 23 retains the PI transfer buffer for misaligned writes to SRAM.
/// Version 24 records the PI bus, SI word registers and diagnostic memories.
/// Version 25 tracks completed ROM-to-RDRAM PI DMAs and deferred save-chip probe eligibility.
pub const FORMAT_VERSION: u32 = 25;

#[derive(Debug, thiserror::Error)]
pub enum SaveStateError {
    #[error("No clean frame within {fields} VI fields or 10 seconds. Your save was not changed.")]
    CaptureTimeout { fields: u64 },
    #[error("not ready yet: {0}")]
    Busy(&'static str),
    #[error("save states are not available: {0}")]
    Unsupported(&'static str),
    #[error("the save state is damaged: {0}")]
    Malformed(#[from] StateDecodeError),
    #[error("the save state does not fit this session: {0}")]
    Incompatible(&'static str),
    #[error(transparent)]
    Renderer(#[from] fn64_render::RenderError),
}

impl From<SaveBlocker> for SaveStateError {
    fn from(blocker: SaveBlocker) -> Self {
        match blocker {
            SaveBlocker::Busy(reason) => Self::Busy(reason),
            SaveBlocker::Unsupported(reason) => Self::Unsupported(reason),
        }
    }
}

/// The runner locals a suspended catalog coroutine resumes from.
#[derive(Clone, Copy)]
struct ParkedRunner {
    ctx: *mut RecompContext,
    exit: *mut BlockExit,
}

thread_local! {
    static PARKED: Cell<Option<ParkedRunner>> = const { Cell::new(None) };
}

/// Lend `ctx` and `exit` to the host for as long as `suspend` keeps this
/// coroutine off the CPU. Clears the loan on unwind too.
pub(crate) fn park(ctx: &mut RecompContext, exit: &mut BlockExit, suspend: impl FnOnce()) {
    struct Loan;
    impl Drop for Loan {
        fn drop(&mut self) {
            PARKED.set(None);
        }
    }
    PARKED.set(Some(ParkedRunner { ctx, exit }));
    let _loan = Loan;
    suspend();
}

/// Run `f` on the parked runner. `None` while no catalog coroutine is parked.
fn with_parked<R>(f: impl FnOnce(&mut RecompContext, &mut BlockExit) -> R) -> Option<R> {
    let ParkedRunner { ctx, exit } = PARKED.get()?;
    // SAFETY: the loan is set only while `park`'s frame, which holds the
    // unique borrows, is suspended on this thread. Host code runs between
    // scheduling steps, so the frame cannot resume during `f`.
    Some(unsafe { f(&mut *ctx, &mut *exit) })
}

/// Where the stepper stands while time passes inside a step. No save can be
/// taken there, but peers can compare their states.
#[cfg(feature = "dynamic-mapped-runtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpenStep {
    /// The word, or the branch of a pending slot.
    pub pc: u64,
    /// The word there has run. Its own time or an exception's entry is left.
    pub ran: bool,
    pub slot: Option<OpenSlot>,
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpenSlot {
    pub pc: u64,
    /// Where its branch leads.
    pub target: u64,
    pub annulled: bool,
}

#[cfg(feature = "dynamic-mapped-runtime")]
thread_local! {
    static OPEN_STEP: Cell<Option<OpenStep>> = const { Cell::new(None) };
}

/// Say where the step stands for as long as `suspend` keeps this coroutine off
/// the CPU. Withdrawn on unwind too.
#[cfg(feature = "dynamic-mapped-runtime")]
pub(crate) fn leave_open(step: OpenStep, suspend: impl FnOnce()) {
    struct Open;
    impl Drop for Open {
        fn drop(&mut self) {
            OPEN_STEP.set(None);
        }
    }
    OPEN_STEP.set(Some(step));
    let _open = Open;
    suspend();
}

#[cfg(feature = "dynamic-mapped-runtime")]
pub(crate) fn open_step() -> Option<OpenStep> {
    OPEN_STEP.get()
}

/// The parked runner's CPU and exit, or `None` inside a step.
#[cfg(all(test, feature = "dynamic-mapped-runtime"))]
pub(crate) fn parked_cpu() -> Option<(RecompContextEvidenceSnapshotV1, BlockExit)> {
    with_parked(|ctx, exit| (ctx.evidence_snapshot_v1(), *exit))
}

#[derive(Clone, Copy)]
struct SavedTlb(TlbEntries);

impl StateCodec for SavedTlb {
    fn encode(&self, out: &mut Vec<u8>) {
        for entry in &self.0 {
            let TlbEntryRaw { page_mask, entry_hi, entry_lo0, entry_lo1 } = entry;
            (*page_mask, *entry_hi).encode(out);
            (*entry_lo0, *entry_lo1).encode(out);
        }
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        let mut entries = [TlbEntryRaw::default(); 32];
        for entry in &mut entries {
            let (page_mask, entry_hi) = StateCodec::decode(input)?;
            let (entry_lo0, entry_lo1) = StateCodec::decode(input)?;
            *entry = TlbEntryRaw { page_mask, entry_hi, entry_lo0, entry_lo1 };
        }
        Ok(Self(entries))
    }
    fn shape(out: &mut String) {
        let TlbEntryRaw { page_mask, entry_hi, entry_lo0, entry_lo1 } = TlbEntryRaw::default();
        out.push_str("SavedTlb 32*");
        shape_of(&((page_mask, entry_hi), (entry_lo0, entry_lo1)), out);
    }
}

fn shape_of<T: StateCodec>(_: &T, out: &mut String) {
    T::shape(out);
}

struct SavedCpu(RecompContextEvidenceSnapshotV1);

macro_rules! cpu_codec {
    ($($field:ident),* $(,)?) => {
        impl StateCodec for SavedCpu {
            fn encode(&self, out: &mut Vec<u8>) {
                SavedTlb(self.0.tlb_entries).encode(out);
                $(self.0.$field.encode(out);)*
            }
            fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
                Ok(Self(RecompContextEvidenceSnapshotV1 {
                    tlb_entries: SavedTlb::decode(input)?.0,
                    $($field: StateCodec::decode(input)?,)*
                }))
            }
            fn shape(out: &mut String) {
                out.push_str("SavedCpu{");
                SavedTlb::shape(out);
                $(field_shape(stringify!($field), |cpu: &Self| Some(&cpu.0.$field), out);)*
                out.push('}');
            }
        }
    };
}
cpu_codec!(
    gprs, hi, lo, physical_fgrs, fpu_cond, fcsr, ll_bit, cop0_count, cop0_compare,
    cop0_count_write, cop0_compare_write, cop0_cond, cop0_status, cop0_cause, cop0_epc,
    cop0_error_epc, cop0_badvaddr, cop0_context, cop0_xcontext, cop0_index, cop0_entry_lo0,
    cop0_entry_lo1, cop0_page_mask, cop0_wired, cop0_entry_hi, cop0_random_phase, cop0_watch_lo,
    cop0_watch_hi, cop0_config, cop0_tag_lo, cop0_ll_addr, cop0_perr,
    cop0_write_latch, cop2_latch, wide_pc, os_interrupt_mask, thread_return_pc,
);

/// The parked runner: its CPU and where the next slice starts. The bank that
/// PC resolves from names this session's program, not the machine, so a load
/// keeps the live one.
struct SavedRunner {
    cpu: SavedCpu,
    /// The low word, if the CPU's `wide_pc` has the address.
    pc: u32,
    shared_tlb: Option<SavedTlb>,
    /// The clock that counted this session, by name, so that a later version
    /// of the same clock refuses it too.
    clock: StateBytes,
    icache_tags: Vec<u32>,
    dcache_tags: Vec<u32>,
    /// The next word can stall on it.
    predecessor: Option<u32>,
    /// Only a session with exact caches has them.
    exact_caches: Option<SavedPrimaryCaches>,
}
state_struct!(SavedRunner {
    cpu,
    pc,
    shared_tlb,
    clock,
    icache_tags,
    dcache_tags,
    predecessor,
    exact_caches,
});

/// [`PrimaryCacheSnapshot`], field by field.
struct SavedPrimaryCaches {
    data_tags: Vec<u32>,
    data_words: Vec<u32>,
    code_words: Vec<u32>,
}
state_struct!(SavedPrimaryCaches { data_tags, data_words, code_words });

impl From<PrimaryCacheSnapshot> for SavedPrimaryCaches {
    fn from(live: PrimaryCacheSnapshot) -> Self {
        let PrimaryCacheSnapshot { data_tags, data_words, code_words } = live;
        Self { data_tags, data_words, code_words }
    }
}

impl From<&SavedPrimaryCaches> for PrimaryCacheSnapshot {
    fn from(saved: &SavedPrimaryCaches) -> Self {
        let SavedPrimaryCaches { data_tags, data_words, code_words } = saved;
        Self {
            data_tags: data_tags.clone(),
            data_words: data_words.clone(),
            code_words: code_words.clone(),
        }
    }
}

struct SavedPiCompletion {
    request: PiDmaRequest,
    owner: PendingPiCompletionOwner,
    bytes_committed: bool,
}
state_struct!(SavedPiCompletion { request, owner, bytes_committed });

enum SavedSiOwner {
    ProcessRdram,
    OsEvent,
}
fn64_runtime::state_enum!(SavedSiOwner { 0 => ProcessRdram, 1 => OsEvent });

struct SavedSiCompletion {
    request: fn64_runtime::SiDmaRequest,
    owner: SavedSiOwner,
}
state_struct!(SavedSiCompletion { request, owner });

use crate::pi::DeferredSaveProbeProgress;
state_struct!(DeferredSaveProbeProgress { last_rom_dma_generation, last_scan_at, scans });

/// Guest-visible [`HostState`] above the device fabric.
struct SavedHost {
    pending_pi_completions: Vec<SavedPiCompletion>,
    pending_si_completion: Option<SavedSiCompletion>,
    controller_manager: ControllerManagerState,
    ai_next_buffer_bug_flag: bool,
    pending_vi_mode: Option<PendingViMode>,
    active_vi_mode: Option<PendingViMode>,
    pending_vi_control: Option<u32>,
    pending_vi_x_scale: Option<f32>,
    pending_vi_y_scale: Option<f32>,
    active_vi_x_scale: f32,
    active_vi_y_scale: f32,
    rsp_boot_images: HashMap<u32, Vec<u8>>,
    loaded_rsp_task: Option<LoadedRspTask>,
    next_rsp_task_admission_generation: RspTaskAdmissionGeneration,
    rsp_task_lineages: HashMap<u32, RspTaskLineage>,
    rsp_interpreter: SavedRspInterpreter,
    flash: save::FlashState,
    rdram_regs: pi::RdramChipRegisterFile,
    guest_running_thread_global: Option<RdramAddr>,
    guest_running_thread_global_mapped: Option<u32>,
    deferred_dom2_probe: DeferredSaveProbeProgress,
    deferred_eeprom_probe: DeferredSaveProbeProgress,
}
state_struct!(SavedHost {
    pending_pi_completions,
    pending_si_completion,
    controller_manager,
    ai_next_buffer_bug_flag,
    pending_vi_mode,
    active_vi_mode,
    pending_vi_control,
    pending_vi_x_scale,
    pending_vi_y_scale,
    active_vi_x_scale,
    active_vi_y_scale,
    rsp_boot_images,
    loaded_rsp_task,
    next_rsp_task_admission_generation,
    rsp_task_lineages,
    rsp_interpreter,
    flash,
    rdram_regs,
    guest_running_thread_global,
    guest_running_thread_global_mapped,
    deferred_dom2_probe,
    deferred_eeprom_probe,
});

impl SavedHost {
    fn capture(host: &HostState) -> Result<Self, SaveBlocker> {
        // Every other HostState field is session configuration, host policy,
        // telemetry, or an owner saved beside this one.
        classify_host_evidence_fields(host);
        let (rdram, len) = (host.runtime_rdram, host.runtime_rdram_len);
        let pending_pi_completions = host
            .pending_pi_completions
            .iter()
            .map(|pending| {
                (pending.rdram == rdram && pending.rdram_len == len)
                    .then_some(SavedPiCompletion {
                        request: pending.request,
                        owner: pending.owner,
                        bytes_committed: pending.bytes_committed,
                    })
                    .ok_or(SaveBlocker::Busy("a PI transfer targets a private buffer"))
            })
            .collect::<Result<_, _>>()?;
        let pending_si_completion = host
            .pending_si_completion
            .map(|pending| {
                let owner = match pending.owner {
                    PendingSiCompletionOwner::ProcessRdram { .. } => SavedSiOwner::ProcessRdram,
                    PendingSiCompletionOwner::OsEvent => SavedSiOwner::OsEvent,
                    PendingSiCompletionOwner::PfsIsPlug(_) => {
                        return Err(SaveBlocker::Busy("a Controller Pak probe is running"))
                    }
                };
                Ok(SavedSiCompletion { request: pending.request, owner })
            })
            .transpose()?;
        Ok(Self {
            pending_pi_completions,
            pending_si_completion,
            controller_manager: host.controller_manager,
            ai_next_buffer_bug_flag: host.ai_next_buffer_bug_flag,
            pending_vi_mode: host.pending_vi_mode,
            active_vi_mode: host.active_vi_mode,
            pending_vi_control: host.pending_vi_control,
            pending_vi_x_scale: host.pending_vi_x_scale,
            pending_vi_y_scale: host.pending_vi_y_scale,
            active_vi_x_scale: host.active_vi_x_scale,
            active_vi_y_scale: host.active_vi_y_scale,
            rsp_boot_images: host.rsp_boot_images.clone(),
            loaded_rsp_task: host.loaded_rsp_task,
            next_rsp_task_admission_generation: host.next_rsp_task_admission_generation,
            rsp_task_lineages: host.rsp_task_lineages.clone(),
            rsp_interpreter: host
                .rsp_interpreter_state
                .save()
                .ok_or(SaveBlocker::Busy("the RSP holds an RDP submission"))?,
            flash: host.flash.clone(),
            rdram_regs: host.rdram_regs.clone(),
            guest_running_thread_global: host.guest_running_thread_global,
            guest_running_thread_global_mapped: host.guest_running_thread_global_mapped,
            deferred_dom2_probe: host.deferred_dom2_probe,
            deferred_eeprom_probe: crate::si::deferred_eeprom_probe_progress(),
        })
    }

    fn apply(self, host: &mut HostState) {
        let (rdram, rdram_len) = (host.runtime_rdram, host.runtime_rdram_len);
        host.pending_pi_completions = self
            .pending_pi_completions
            .into_iter()
            .map(|SavedPiCompletion { request, owner, bytes_committed }| PendingPiCompletion {
                request,
                rdram,
                rdram_len,
                owner,
                bytes_committed,
            })
            .collect();
        host.pending_si_completion =
            self.pending_si_completion.map(|SavedSiCompletion { request, owner }| {
                PendingSiCompletion {
                    request,
                    owner: match owner {
                        SavedSiOwner::ProcessRdram => {
                            PendingSiCompletionOwner::ProcessRdram { rdram, rdram_len }
                        }
                        SavedSiOwner::OsEvent => PendingSiCompletionOwner::OsEvent,
                    },
                }
            });
        host.controller_manager = self.controller_manager;
        host.ai_next_buffer_bug_flag = self.ai_next_buffer_bug_flag;
        host.pending_vi_mode = self.pending_vi_mode;
        host.active_vi_mode = self.active_vi_mode;
        host.pending_vi_control = self.pending_vi_control;
        host.pending_vi_x_scale = self.pending_vi_x_scale;
        host.pending_vi_y_scale = self.pending_vi_y_scale;
        host.active_vi_x_scale = self.active_vi_x_scale;
        host.active_vi_y_scale = self.active_vi_y_scale;
        host.rsp_boot_images = self.rsp_boot_images;
        host.loaded_rsp_task = self.loaded_rsp_task;
        host.next_rsp_task_admission_generation = self.next_rsp_task_admission_generation;
        host.rsp_task_lineages = self.rsp_task_lineages;
        host.rsp_interpreter_state =
            task_dispatch::RspInterpreterStateEvidenceSnapshot::load(self.rsp_interpreter);
        host.flash = self.flash;
        host.rdram_regs = self.rdram_regs;
        host.guest_running_thread_global = self.guest_running_thread_global;
        host.guest_running_thread_global_mapped = self.guest_running_thread_global_mapped;
        host.deferred_dom2_probe = self.deferred_dom2_probe;
        crate::si::restore_deferred_eeprom_probe_progress(self.deferred_eeprom_probe);
        #[cfg(feature = "dynamic-mapped-runtime")]
        crate::host::note_mapped_running_thread_global_pending(
            host.guest_running_thread_global_mapped.is_some()
                && host.guest_running_thread_global.is_none(),
        );
    }
}

/// What sizes the next RDP command list, and the name of the policy that set
/// the completion times so far.
struct SavedRdpWork {
    policy: Vec<u8>,
    drawing: SavedDrawing,
}
state_struct!(SavedRdpWork { policy, drawing });

struct SavedDrawing(RdpWorkWalker);

impl StateCodec for SavedDrawing {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.registers().encode(out);
    }
    fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
        StateCodec::decode(input).map(|registers| Self(RdpWorkWalker::from_registers(registers)))
    }
    fn shape(out: &mut String) {
        out.push_str("SavedDrawing{");
        shape_of(&RdpWorkWalker::default().registers(), out);
        out.push('}');
    }
}

fn rdp_policy_name() -> Vec<u8> {
    task_dispatch::rdp_retirement_policy().as_str().into()
}

struct SessionState {
    runner: SavedRunner,
    executor: ExecutorState,
    fabric: DeviceFabricState,
    host: SavedHost,
    rsp_phase: Option<SavedPollingTask>,
    rdp_work: SavedRdpWork,
    mmio: MmioSpace,
    renderer: Option<StateBytes>,
    rdram: StateBytes,
}
state_struct!(SessionState {
    runner,
    executor,
    fabric,
    host,
    rsp_phase,
    rdp_work,
    mmio,
    renderer,
    rdram,
});

/// The exit a slice stopped at, when the next slice simply continues there.
fn resume_key(ctx: &RecompContext, exit: BlockExit) -> Option<ExecutionKey> {
    match exit {
        BlockExit::Checkpoint(next) | BlockExit::Yield(next) => Some(next),
        BlockExit::WideTransfer { source_bank } => {
            let wide = ctx.wide_pc.expect("a wide transfer names its target");
            Some(ExecutionKey::new(source_bank, wide.low()))
        }
        _ => None,
    }
}

/// Why the session cannot be saved or loaded right now. `Busy` clears within
/// a few scheduling steps; `Unsupported` never does.
///
/// Call between scheduling steps, on the emulation thread.
pub fn blocker() -> Option<SaveBlocker> {
    if si::authoritative_controller_input_installed() {
        return Some(SaveBlocker::Unsupported("a netplay session is running"));
    }
    if si::held_controller_time_target().is_some() {
        return Some(SaveBlocker::Busy("the last step waited for controller input"));
    }
    parked_blocker()
}

fn parked_blocker() -> Option<SaveBlocker> {
    if let Some(blocker) = with_executor(|executor| executor.save_blocker()) {
        return Some(blocker);
    }
    if let Some(reason) = crate::extension::save_blocker_reason() {
        return Some(SaveBlocker::Busy(reason));
    }
    if with_host(|host| host.runtime_rdram_len != DEFAULT_RDRAM_SIZE) {
        return Some(SaveBlocker::Unsupported("this program does not run in the catalog lane"));
    }
    if with_parked(|ctx, exit| resume_key(ctx, *exit)).flatten().is_none() {
        return Some(SaveBlocker::Busy("the CPU is not at a block boundary"));
    }
    if task_dispatch::HLE_RENDER_CONTINUATION.with_borrow(Option::is_some)
        || task_dispatch::async_lle_render_pending()
    {
        return Some(SaveBlocker::Busy("a graphics task is rendering"));
    }
    with_host(|host| {
        if !host.pending_host_interrupt_routes.is_empty() || !host.completed_pfs_is_plug.is_empty()
        {
            return Some(SaveBlocker::Busy("the host is delivering an interrupt"));
        }
        host.device_fabric.save_blocker()
    })
}

/// Pure, side-effect-free runner status for R3 Q-CPU evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ParkedRunnerQuietStatus {
    pub parked: bool,
    pub exit_checkpoint_or_yield: bool,
    pub exit_wide_transfer: bool,
    pub open_step_active: bool,
    pub open_step_delay_slot: bool,
    pub cop0_count_write_pending: bool,
    pub cop0_compare_write_pending: bool,
}

pub(crate) fn parked_runner_quiet_status() -> ParkedRunnerQuietStatus {
    #[cfg(feature = "dynamic-mapped-runtime")]
    let (open_step_active, open_step_delay_slot) = match open_step() {
        Some(step) => (true, step.slot.is_some()),
        None => (false, false),
    };
    #[cfg(not(feature = "dynamic-mapped-runtime"))]
    let (open_step_active, open_step_delay_slot) = (false, false);

    match with_parked(|ctx, exit| {
        let exit_checkpoint_or_yield =
            matches!(*exit, BlockExit::Checkpoint(_) | BlockExit::Yield(_));
        let exit_wide_transfer = matches!(*exit, BlockExit::WideTransfer { .. });
        let (cop0_count_write_pending, cop0_compare_write_pending) =
            ctx.has_pending_cop0_timing_writes();
        ParkedRunnerQuietStatus {
            parked: true,
            exit_checkpoint_or_yield,
            exit_wide_transfer,
            open_step_active,
            open_step_delay_slot,
            cop0_count_write_pending,
            cop0_compare_write_pending,
        }
    }) {
        Some(status) => status,
        None => ParkedRunnerQuietStatus {
            parked: false,
            exit_checkpoint_or_yield: false,
            exit_wide_transfer: false,
            open_step_active,
            open_step_delay_slot,
            cop0_count_write_pending: false,
            cop0_compare_write_pending: false,
        },
    }
}

/// The `FN64_EXC_*` switches keep fields, last writers and recent history for
/// one timeline. A load would mix another one into them.
pub(crate) fn diagnostics_blocker() -> Option<SaveBlocker> {
    crate::recompiled::exception_forensics::armed().then_some(SaveBlocker::Unsupported(
        "an FN64_EXC_* switch is on, and its records cannot follow a load; run without it to load",
    ))
}

/// Why the session cannot be replaced right now: exception diagnostics that a
/// load would falsify, [`blocker`], or an EEPROM block the chip accepted but
/// has not programmed. A load would drop that block before the player's save
/// file, or a backup of it, ever held it.
pub fn load_blocker() -> Option<SaveBlocker> {
    diagnostics_blocker().or_else(blocker).or_else(|| {
        with_host(|host| host.device_fabric.pi_dma().pending_eeprom_write_snapshot())
            .map(|_| SaveBlocker::Busy("the cartridge is writing a save"))
    })
}

/// Encode the session, then continue it from the encoded state, so this
/// timeline and a later [`LoadableState::restore`] start from the same
/// machine: anything left out of the format is reset in both.
///
/// Refuses when a WASM extension is armed so callers cannot silently omit the
/// 340-byte extension checkpoint; use [`capture_with_extension`] instead.
pub fn capture() -> Result<Vec<u8>, SaveStateError> {
    if crate::extension::has_installed_extension() {
        return Err(SaveStateError::Incompatible(
            "an active WASM extension requires the extension-aware save-state transaction",
        ));
    }
    let state = read_session(false)?;
    let bytes = encode_state(&state);
    apply(state)?;
    Ok(bytes)
}

/// Extension-aware session capture. Captures both the machine bytes and,
/// when a WASM extension is armed, its deterministic 340-byte
/// [`crate::extension::ExtensionCheckpoint`].
pub fn capture_with_extension(
) -> Result<(Vec<u8>, Option<crate::extension::ExtensionCheckpoint>), SaveStateError> {
    capture_checkpoint(false)
}

/// Copy the parked owners without reinstalling them or publishing GPU writes
/// into the guest. The returned bytes are an internal StateCodec transfer,
/// never the machine payload of a file.
pub fn capture_detached(
) -> Result<(Vec<u8>, Option<crate::extension::ExtensionCheckpoint>), SaveStateError> {
    if let Some(reason) = clean_frame_blocker() {
        return Err(reason.into());
    }
    capture_checkpoint(true)
}

fn capture_checkpoint(
    detached: bool,
) -> Result<(Vec<u8>, Option<crate::extension::ExtensionCheckpoint>), SaveStateError> {
    let checkpoint = if crate::extension::has_installed_extension() {
        let Some(cp) = crate::extension::current_checkpoint() else {
            return Err(SaveStateError::Busy("a WASM extension event is running"));
        };
        Some(cp)
    } else {
        None
    };
    let state = read_session(detached)?;
    let bytes = encode_state(&state);
    if !detached {
        apply(state)?;
    }
    Ok((bytes, checkpoint))
}

/// The extension-aware path captures the checkpoint at this same park.
/// All other eligibility and Q terms come from the same peeks as the census.
pub fn clean_frame_blocker() -> Option<SaveBlocker> {
    if primary_cache::exact() {
        return Some(SaveBlocker::Unsupported("exact primary caches are enabled"));
    }
    if let Some(reason) = diagnostics_blocker().or_else(blocker) {
        return Some(reason);
    }
    let park = crate::save_moment_census::current_park();
    let checkpointed = crate::save_moment_census::EligibilityFlags::WASM_EXTENSION_ACTIVE;
    if park.eligibility.bits() & !checkpointed.bits() != 0 {
        return Some(SaveBlocker::Unsupported(
            "this session cannot produce a console state",
        ));
    }
    if !park.quiet_raw.is_empty() || !park.cut.is_empty() {
        return Some(SaveBlocker::Busy("waiting for a clean video field"));
    }
    None
}

/// Session configuration used by the file adapter at restore preflight.
pub fn live_timing() -> (&'static str, &'static str) {
    (
        recompiled::selected_clock().name(),
        task_dispatch::rdp_retirement_policy().as_str(),
    )
}

pub fn sole_save_thread() -> Option<ThreadId> {
    with_executor(|exec| exec.sole_save_thread())
}

/// A decoded [`capture`], not yet installed.
pub struct LoadableState(SessionState);

impl LoadableState {
    pub fn decode(bytes: &[u8]) -> Result<Self, SaveStateError> {
        Ok(Self(decode_state(bytes)?))
    }

    /// The cartridge save device's bytes, which [`Self::restore`] writes over
    /// the player's current ones.
    pub fn cartridge_save(&self) -> Option<&[u8]> {
        self.0.fabric.cartridge.bytes.as_deref()
    }

    /// Raw image of the Controller Pak in `port`, which [`Self::restore`]
    /// mounts in place of the player's current one.
    pub fn controller_pak_image(&self, port: usize) -> Option<&[u8]> {
        self.0.executor.controller_pak_image(port)
    }

    /// Refuse a state this session can never take, such as one another clock,
    /// save chip, accessory or RDP policy made. The host decides all of that, so running
    /// the guest does not change the answer. Changes nothing, so ask before
    /// anything that does. [`Self::restore`] asks again.
    pub fn check(&self) -> Result<(), SaveStateError> {
        if let Some(blocker @ SaveBlocker::Unsupported(_)) = load_blocker() {
            return Err(blocker.into());
        }
        self.check_session()?;
        check_state(&self.0, &self.0.rdram.0)
    }

    /// The controllers must hold the accessories the state was made with, and
    /// RDP work must be charged by the same policy.
    fn check_session(&self) -> Result<(), SaveStateError> {
        if self.0.rdp_work.policy != rdp_policy_name() {
            return Err(SaveStateError::Incompatible(
                "it was made under another FN64_RDP_RETIREMENT_POLICY",
            ));
        }
        with_executor(|live| live.accessory_mismatch(&self.0.executor))
            .map_or(Ok(()), |reason| Err(SaveStateError::Incompatible(reason)))
    }

    /// Replace the session, which must run the cartridge the state was
    /// captured from. An error leaves the session unchanged.
    ///
    /// Refuses when a WASM extension is armed; use [`Self::restore_with_extension`]
    /// with a validated [`crate::extension::PreparedExtensionRestore`] instead.
    pub fn restore(self) -> Result<(), SaveStateError> {
        if crate::extension::has_installed_extension() {
            return Err(SaveStateError::Incompatible(
                "an active WASM extension requires the extension-aware save-state restore",
            ));
        }
        self.restore_inner(None)
    }

    /// Replace the session together with a pre-validated extension checkpoint.
    ///
    /// Checks extension policy and live range/executable eligibility BEFORE
    /// mutating the machine, and publishes the prepared extension checkpoint
    /// infallibly strictly after machine restore succeeds and before guest
    /// code resumes.
    pub fn restore_with_extension(
        self,
        prepared: Option<crate::extension::PreparedExtensionRestore>,
    ) -> Result<(), SaveStateError> {
        let armed = crate::extension::has_installed_extension();
        match (armed, &prepared) {
            (true, None) | (false, Some(_)) => {
                return Err(SaveStateError::Incompatible(
                    "extension checkpoint presence does not match the live session",
                ));
            }
            (true, Some(prep)) => {
                if crate::extension::validate_checkpoint_for_live(prep.checkpoint()).is_err() {
                    return Err(SaveStateError::Incompatible(
                        "the extension checkpoint is incompatible with the live extension or memory ranges",
                    ));
                }
            }
            (false, None) => {}
        }
        self.restore_inner(prepared)
    }

    fn restore_inner(
        self,
        prepared: Option<crate::extension::PreparedExtensionRestore>,
    ) -> Result<(), SaveStateError> {
        if let Some(blocker) = diagnostics_blocker().or_else(blocker) {
            return Err(blocker.into());
        }
        self.check_session()?;
        apply(self.0)?;
        invalidate_presentation();
        if let Some(prep) = prepared {
            crate::extension::publish_prepared_restore(prep);
        }
        restart_audio();
        Ok(())
    }
}

fn invalidate_presentation() {
    #[cfg(feature = "dynamic-mapped-runtime")]
    crate::recompiled::invalidate_observed_code_active_cache();
    task_dispatch::rdp_cost_shadow::save_state_loaded();
    drop(vi::take_presented_source_field());
    drop(vi::take_presented_post_vi_field());
}

/// The cartridge save and the port 1 Controller Pak image as the session holds
/// them now, stored on disk or not.
pub fn live_saves() -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let cartridge = with_host(|host| host.device_fabric.pi_dma_mut().save_snapshot_bytes());
    let pak = with_executor(|executor| {
        executor.retained_controller_pak_mut(0).map(|pak| pak.raw_image().to_vec())
    });
    (cartridge, pak)
}

/// Move the host audio stream to the loaded timeline, starting with the DMAs
/// that timeline already has in flight.
fn restart_audio() {
    let (rdram, period, (dmas, playing)) = with_host(|host| {
        (
            host.runtime_rdram,
            host.device_fabric.ai_sample_period(),
            host.device_fabric.ai_dmas_in_flight(),
        )
    });
    task_dispatch::reset_audio_idle_silence_tracking();
    let registered = task_dispatch::AUDIO_BACKEND.with_borrow_mut(|backend| {
        backend.as_mut().map(|backend| backend.restart_timeline()).is_some()
    });
    if !registered {
        return;
    }
    if let Ok(period) = period {
        task_dispatch::notify_audio_sample_period(period);
    }
    for (id, request) in dmas {
        // SAFETY: the registered RDRAM allocation covers the audio bound, and
        // no guest runs here.
        unsafe {
            task_dispatch::deliver_ai_buffer(
                rdram,
                request.dram_addr.offset() as usize,
                request.len as usize,
                Some(id),
            )
        };
    }
    if let Some(start) = playing {
        task_dispatch::notify_audio_dma_started(start);
    }
}

fn live_clock() -> StateBytes {
    StateBytes(recompiled::selected_clock().name().into())
}

fn read_session(detached: bool) -> Result<SessionState, SaveStateError> {
    // A direct capture reports an unfinished CPU turn first, even when the
    // manual save UI is disabled for the entire netplay session.
    if let Some(blocker) = with_executor(|executor| executor.save_blocker()).or_else(blocker) {
        return Err(blocker.into());
    }
    let mut copy = detached.then(|| vec![0; DEFAULT_RDRAM_SIZE]);
    let mut state = read_parked(copy.as_deref_mut())?;
    if let Some(copy) = copy {
        state.rdram = StateBytes(copy);
    }
    Ok(state)
}

// With a detached destination the large image stays in the caller's allocation.
fn read_parked(copy: Option<&mut [u8]>) -> Result<SessionState, SaveStateError> {
    let host = with_host(|host| SavedHost::capture(host))?;
    let rsp_phase =
        save_lle_poll().map_err(|()| SaveStateError::Busy("the RSP holds an RDP submission"))?;
    // SAFETY: no guest runs until this returns; see `live_rdram`.
    let live = unsafe { live_rdram() };
    // Both detached callers reject unresolved targets before this copy.
    let detached = copy.is_some();
    let renderer = task_dispatch::RENDER_BACKEND.with_borrow_mut(|backend| {
        if let Some(image) = copy {
            image.copy_from_slice(live);
            let Some(backend) = backend else { return Ok(None) };
            return backend
                .backend_mut("save state")
                .save_renderer_state(image)
                .map(|state| Some(StateBytes(state)));
        }
        let Some(backend) = backend else { return Ok(None) };
        recompiled::track_rdp_renderer_mutation(live, |rdram| {
            backend.backend_mut("save state").save_renderer_state(rdram)
        })
        .map(|state| Some(StateBytes(state)))
    })?;
    let runner = with_parked(|ctx, exit| {
        let next = resume_key(ctx, *exit).expect("checked by blocker");
        SavedRunner {
            cpu: SavedCpu(ctx.evidence_snapshot_v1()),
            pc: next.pc.get(),
            shared_tlb: shared_tlb().map(SavedTlb),
            clock: live_clock(),
            icache_tags: fn64_cpu_runtime::cpi::icache_tags().to_vec(),
            dcache_tags: fn64_cpu_runtime::cpi::dcache_tags().to_vec(),
            predecessor: fn64_cpu_runtime::cpi::predecessor(),
            exact_caches: primary_cache::snapshot().map(Into::into),
        }
    })
    .expect("checked by blocker");
    Ok(SessionState {
        runner,
        executor: with_executor(|executor| executor.save_state()),
        fabric: with_host(|host| host.device_fabric.save_state()),
        host,
        rsp_phase,
        rdp_work: SavedRdpWork {
            policy: rdp_policy_name(),
            drawing: SavedDrawing(task_dispatch::rdp_work::drawing_state()),
        },
        mmio: ai::MMIO.with_borrow(Clone::clone),
        renderer,
        rdram: StateBytes(if detached { Vec::new() } else { live.to_vec() }),
    })
}

/// Whether `state` can belong to this session. Reads only. The renderer may
/// still be at work, so this compares the format of its part and leaves the
/// contents to [`apply`] or `check_renderer_contents`.
fn check_state(state: &SessionState, rdram: &[u8]) -> Result<(), SaveStateError> {
    let SessionState { runner, executor, fabric, renderer, .. } = state;
    let refuse = |reason| Err(SaveStateError::Incompatible(reason));
    if runner.clock != live_clock() {
        return refuse("another CPU clock made it");
    }
    match &runner.exact_caches {
        saved if saved.is_some() != primary_cache::exact() => {
            return refuse("another model of the CPU caches made it");
        }
        Some(saved) if !PrimaryCacheSnapshot::from(saved).is_possible() => {
            return refuse("the CPU caches have another size");
        }
        _ => (),
    }
    if runner.icache_tags.len() != fn64_cpu_runtime::cpi::icache_tags().len() {
        return refuse("the instruction cache has another size");
    }
    if !primary_cache::valid_data_tags(&runner.dcache_tags) {
        return refuse("the data cache tags are impossible");
    }
    if !RecompContext::accepts_evidence_snapshot_v1(&runner.cpu.0) {
        return refuse("the CPU registers are impossible");
    }
    if rdram.len() != DEFAULT_RDRAM_SIZE {
        return refuse("RDRAM has another size");
    }
    if !executor.is_possible() {
        return refuse("the CPU clock is impossible");
    }
    if !with_executor(|live| live.accepts_state(executor)) {
        return refuse("the CPU thread differs");
    }
    if !with_host(|live| live.device_fabric.accepts_cartridge_save(&fabric.cartridge)) {
        return refuse("the cartridge save type differs");
    }
    let live = task_dispatch::RENDER_BACKEND
        .with_borrow(|backend| backend.as_ref().map(|backend| backend.state_format()));
    match (live, renderer) {
        (None, None) => Ok(()),
        (Some(Some(format)), Some(state)) if state.0.starts_with(&format.to_le_bytes()) => Ok(()),
        _ => refuse("the renderer differs"),
    }
}

/// Decode the renderer's whole part, for a caller that changes something
/// before [`apply`] decodes it again. Follows [`check_state`].
#[cfg(feature = "dynamic-mapped-runtime")]
fn check_renderer_contents(state: &SessionState) -> Result<(), SaveStateError> {
    let check = task_dispatch::RENDER_BACKEND
        .with_borrow(|backend| backend.as_ref().map(|backend| backend.state_check()));
    match (check, &state.renderer) {
        (Some(check), Some(renderer)) => Ok(check(&renderer.0)?),
        _ => Ok(()),
    }
}

/// Every check that can fail runs before the first owner changes.
fn apply(mut state: SessionState) -> Result<(), SaveStateError> {
    let rdram = StateBytes(std::mem::take(&mut state.rdram.0));
    apply_parked(state, &rdram)
}

fn apply_parked(state: SessionState, rdram: &StateBytes) -> Result<(), SaveStateError> {
    check_state(&state, &rdram.0)?;
    let SessionState {
        runner,
        executor,
        fabric,
        host,
        rsp_phase,
        rdp_work,
        mmio,
        renderer,
        rdram: _,
    } = state;
    let icache_tags = runner.icache_tags.try_into().expect("counted by check_state");
    task_dispatch::RENDER_BACKEND.with_borrow_mut(|backend| match (backend, &renderer) {
        (Some(backend), Some(state)) => backend
            .backend_mut("load state")
            .load_renderer_state(&state.0)
            .map_err(SaveStateError::from),
        _ => Ok(()),
    })?;

    task_dispatch::clear_gpu_resident_ranges();
    // SAFETY: no guest runs until this returns; see `live_rdram`.
    track_save_state_load(unsafe { live_rdram() }, &rdram.0);
    with_executor(|live| live.load_state(executor));
    with_host(|live| {
        live.device_fabric.load_state(fabric);
        host.apply(live);
    });
    load_lle_poll(rsp_phase);
    task_dispatch::rdp_work::set_drawing_state(rdp_work.drawing.0);
    ai::MMIO.set(mmio);
    set_shared_tlb(runner.shared_tlb.map(|tlb| tlb.0));
    fn64_cpu_runtime::cpi::restore_icache_tags(&icache_tags);
    fn64_cpu_runtime::cpi::restore_dcache_tags(
        runner.dcache_tags.as_slice().try_into().expect("counted by check_state"),
    );
    fn64_cpu_runtime::cpi::restore_predecessor(runner.predecessor);
    primary_cache::restore(runner.exact_caches.as_ref().map(Into::into).as_ref());
    fn64_cpu_runtime::discard_executable_write_boundary();
    fn64_cpu_runtime::discard_interrupt_window_boundary();
    with_parked(|ctx, exit| {
        let live = resume_key(ctx, *exit).expect("checked by blocker");
        ctx.restore_evidence_snapshot_v1(&runner.cpu.0);
        *exit = match ctx.wide_pc {
            Some(_) => BlockExit::WideTransfer {
                source_bank: live.bank,
            },
            None => BlockExit::Checkpoint(ExecutionKey::new(live.bank, GuestPc::new(runner.pc))),
        };
    })
    .expect("the runner is still parked");
    crate::save_moment_census::bump_timeline_generation();
    Ok(())
}

/// # Safety
/// The caller must be the emulation thread between scheduling steps, and must
/// drop the slice before the guest or another owner of RDRAM runs.
unsafe fn live_rdram<'a>() -> &'a mut [u8] {
    let (rdram, len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    assert_eq!(len, DEFAULT_RDRAM_SIZE);
    // SAFETY: the registered allocation lives until session teardown.
    unsafe { std::slice::from_raw_parts_mut(rdram, len) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_runtime::state_codec::state_shape;
    use sha2::{Digest, Sha256};

    /// The versions since shapes are pinned, with the first bytes of the SHA-256
    /// of each. Append to it: an entry that changes is a version with two
    /// encodings.
    const SHAPES: [(u32, &str); 13] = [
        (13, "04eefa8e3c4d748e80fd36ef2a25b448"),
        (14, "9b472917790bd23bafceb9e2a2d97237"),
        (15, "b3b32e1e1cbb99a4fd4c68b4687f9d19"),
        (16, "706fe8b75cebfc1bc35953d63569a66b"),
        (17, "bc5b055c0820277f940e101448ba416d"),
        (18, "a0b84566cf5c9eb86e4c24054e11c4d8"),
        (19, "5916be1e8984f637541729f164667b97"),
        (20, "13e52f3a7c443490d774dca091a33f4f"),
        (21, "f7ba80cc7f244716f14b0458f47f6278"),
        (22, "2d83e0b9469a5ff350320aaf163ea84a"),
        (23, "3e5ec22b70584d1aa1f2ba27fa118a51"),
        (24, "e1fdb1b5880d8acb251befdc53438580"),
        (25, "761b93b7bebd94d06ffc29cfa5a6eb76"),
    ];

    #[test]
    fn the_format_version_names_one_encoding() {
        assert!(SHAPES.windows(2).all(|pair| pair[0].0 < pair[1].0), "a version is listed once");
        let shape = format!(
            "{}\nrenderer:{}",
            state_shape::<SessionState>(),
            fn64_render_wgpu::renderer_state_shape(),
        );
        let digest: String =
            Sha256::digest(&shape).iter().take(16).map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            SHAPES.last(),
            Some(&(FORMAT_VERSION, digest.as_str())),
            "the encoding of a saved type changed. Raise FORMAT_VERSION and append the new pair. \
             The encoding is now:\n{shape}"
        );
    }
}

/// In-process only. The session adapter owns the concrete renderer and
/// supplies its actual readback policy before erasing the backend type.
#[cfg(feature = "dynamic-mapped-runtime")]
#[doc(hidden)]
pub mod rollback {
    use super::*;
    use fn64_runtime::{
        ControllerInputSource, ControllerPollOrdinal, ControllerPortSet, InputBundle,
        InputPollRequest, InputSourceError, NetplaySessionId,
    };
    use std::rc::Rc;

    #[derive(Clone, Copy)]
    pub enum Readback {
        MaterializeHostDigest,
        DeferredGpuResident,
    }

    impl Readback {
        pub fn blocker(self) -> Option<SaveBlocker> {
            match self {
                Self::MaterializeHostDigest => None,
                Self::DeferredGpuResident => Some(SaveBlocker::Unsupported(
                    "rollback requires MaterializeHostDigest",
                )),
            }
        }
    }

    fn catalog_blocker() -> Option<SaveBlocker> {
        let catalog = with_host(|host| {
            host.canonical_recompiled_program.is_some() && host.owned_runtime_rdram.is_some()
        });
        if !catalog
            || !with_executor(|exec| exec.quiet_snapshot().guest_kernel)
            || primary_cache::exact()
        {
            return Some(SaveBlocker::Unsupported(
                "rollback requires a dynamic GuestKernel catalog",
            ));
        }
        None
    }

    /// Every port's Controller Pak image, including one whose controller is
    /// unplugged.
    pub fn controller_paks() -> [Option<Vec<u8>>; 4] {
        with_executor(|exec| {
            std::array::from_fn(|port| {
                exec.retained_controller_pak(port)
                    .map(|pak| pak.raw_image().to_vec())
            })
        })
    }

    // Admission can consume exactly one logged bundle. A second poll must
    // stop in SI even when both transactions occur within a single field.
    #[derive(Clone)]
    struct Feed(Rc<Cell<Option<InputBundle>>>);

    impl ControllerInputSource for Feed {
        fn take_for_poll(
            &mut self,
            request: InputPollRequest,
        ) -> Result<InputBundle, InputSourceError> {
            self.0.take().ok_or(InputSourceError::Missing {
                ordinal: request.poll_ordinal,
            })
        }
    }

    /// Installed only by the dynamic boot adapter, which owns an in-memory
    /// save device and the unpublished AI journal throughout this guard.
    pub struct Machine {
        input: AuthoritativeControllerInput,
        feed: Feed,
        session: NetplaySessionId,
        ports: ControllerPortSet,
        scratch: Vec<u8>,
    }

    /// Opaque allocation identity for measuring ring reuse independently of
    /// transient storage returned by the runtime and renderer.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Storage {
        ram: *const u8,
        owners: *const u8,
        scratch: *const u8,
        reserved: usize,
    }

    struct Saved {
        feed: Feed,
        poll: si::PollCheckpoint,
        exit: BlockExit,
        len: usize,
    }

    pub struct Checkpoint {
        rdram: StateBytes,
        owners: Box<[u8]>,
        saved: Option<Saved>,
    }

    impl Checkpoint {
        pub fn new(owner_bytes: usize) -> Self {
            Self {
                rdram: StateBytes(vec![0; DEFAULT_RDRAM_SIZE]),
                owners: vec![0; owner_bytes].into_boxed_slice(),
                saved: None,
            }
        }

        pub fn payload_bytes(&self) -> Option<usize> {
            self.saved.as_ref().map(|saved| {
                DEFAULT_RDRAM_SIZE
                    + saved.len
                    + size_of::<si::PollCheckpoint>()
                    + size_of::<BlockExit>()
            })
        }

        pub fn reserved_bytes(&self) -> usize {
            size_of::<Self>() + self.rdram.0.capacity() + self.owners.len()
        }
    }

    impl Machine {
        pub fn install(
            readback: Readback,
            session: NetplaySessionId,
            ports: ControllerPortSet,
            first: ControllerPollOrdinal,
            owner_bytes: usize,
        ) -> Result<Self, SaveStateError> {
            if let Some(reason) = readback.blocker().or_else(catalog_blocker) {
                return Err(reason.into());
            }
            let feed = Feed(Rc::new(Cell::new(None)));
            let input = AuthoritativeControllerInput::install(
                Box::new(feed.clone()),
                session,
                ports,
                first,
            )
            .map_err(|_| SaveStateError::Incompatible("cannot install rollback input"))?;
            Ok(Self {
                input,
                feed,
                session,
                ports,
                scratch: Vec::with_capacity(owner_bytes),
            })
        }

        pub fn storage(&self, slot: &Checkpoint) -> Storage {
            Storage {
                ram: slot.rdram.0.as_ptr(),
                owners: slot.owners.as_ptr(),
                scratch: self.scratch.as_ptr(),
                reserved: slot.reserved_bytes() + self.scratch.capacity(),
            }
        }

        fn blocker(&self) -> Option<SaveBlocker> {
            if self.feed.0.get().is_some() || open_step().is_some() {
                return Some(SaveBlocker::Busy("a rollback step is open"));
            }
            if crate::extension::has_installed_extension()
                || crate::memory_rules::has_active_rules()
            {
                return Some(SaveBlocker::Unsupported(
                    "rollback cannot rewind extensions or memory rules",
                ));
            }
            if let Some(reason) = diagnostics_blocker().or_else(parked_blocker) {
                return Some(reason);
            }
            task_dispatch::RENDER_BACKEND.with_borrow(|slot| {
                let Some(backend) = slot.as_ref() else {
                    return Some(SaveBlocker::Unsupported("no rollback renderer"));
                };
                if backend.state_format().is_none() {
                    return Some(SaveBlocker::Unsupported(
                        "renderer cannot checkpoint RDP state",
                    ));
                }
                if !backend
                    .try_save_coherence_snapshot()
                    .is_some_and(|s| s.is_strictly_coherent())
                    || task_dispatch::has_gpu_resident_ranges()
                {
                    return Some(SaveBlocker::Busy(
                        "the renderer has unresolved targets or publications",
                    ));
                }
                None
            })
        }

        fn eligible(&self) -> Result<si::PollCheckpoint, SaveStateError> {
            let poll = self.input.checkpoint()?;
            if let Some(reason) = self.blocker() {
                return Err(reason.into());
            }
            Ok(poll)
        }

        pub fn capture(&mut self, slot: &mut Checkpoint) -> Result<(), SaveStateError> {
            let poll = self.eligible()?;
            slot.saved = None;
            let state = read_parked(Some(&mut slot.rdram.0))?;
            if state
                .renderer
                .as_ref()
                .is_some_and(|gpu| gpu.0.len() > self.scratch.capacity())
            {
                return Err(SaveStateError::Busy(
                    "the renderer exceeds the checkpoint budget",
                ));
            }
            self.scratch.clear();
            state.encode(&mut self.scratch);
            let len = self.scratch.len();
            let out = slot.owners.get_mut(..len).ok_or(SaveStateError::Busy(
                "the checkpoint exceeds the owner budget",
            ))?;
            out.copy_from_slice(&self.scratch);
            let exit = with_parked(|_, exit| *exit).expect("checked parked runner");
            slot.saved = Some(Saved {
                feed: self.feed.clone(),
                poll,
                exit,
                len,
            });
            Ok(())
        }

        /// A checkpoint this session cannot load is refused before anything
        /// live changes, including the crash it was meant to rewind.
        pub fn restore(&self, slot: &Checkpoint) -> Result<ControllerPollOrdinal, SaveStateError> {
            let Some(saved) = &slot.saved else {
                return Err(SaveStateError::Incompatible("empty rollback checkpoint"));
            };
            if !Rc::ptr_eq(&saved.feed.0, &self.feed.0) {
                return Err(SaveStateError::Incompatible("another rollback session"));
            }
            let crash = crate::session_crash();
            match self.input.checkpoint() {
                // The crash may have left its SI poll half admitted, which the
                // rewind discards. An ended session or source stays refused.
                Err(SaveStateError::Busy(_)) if crash.is_some() => (),
                poll => {
                    poll?;
                }
            }
            let state = LoadableState(decode_state(&slot.owners[..saved.len])?);
            state.check_session()?;
            check_state(&state.0, &slot.rdram.0)?;
            check_renderer_contents(&state.0)?;
            // An RSP batch can span the VI where correction stops the pump.
            // Its guest retirement cannot fire until we resume, so join it
            // on the abandoned timeline, while that timeline still has the
            // CPU that started it.
            if task_dispatch::async_lle_render_pending() {
                task_dispatch::join_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
            }
            let Some(crash) = crash else {
                return self.restore_parked(state, slot, saved);
            };
            let restored = self
                .replace_crashed_cpu(saved)
                .and_then(|()| self.restore_parked(state, slot, saved));
            if restored.is_err() {
                // Nothing was rewound, so the session is still the crashed one.
                crate::guest_crash::record_session_fault(crash.export, crash.message);
            }
            restored
        }

        /// A crash strands the guest coroutine inside the faulting instruction
        /// and latches the executor for good. Unwind it and park a new one on
        /// a masked idle loop, where [`apply_parked`] can install the
        /// checkpoint. The loop, its stack and its clock are all overwritten.
        fn replace_crashed_cpu(&self, saved: &Saved) -> Result<(), SaveStateError> {
            const SCRATCH: u32 = DEFAULT_RDRAM_SIZE as u32 - 0x1000;
            const STACK: u32 = SCRATCH + 0x100;
            const HANDLE: u32 = SCRATCH + 0x200;
            const KSEG0: u32 = 0x8000_0000;
            let (thread, priority, pif, paks) = with_executor(|exec| {
                let thread = exec.sole_save_thread().ok_or(SaveStateError::Unsupported(
                    "the host owns guest threads or queues",
                ))?;
                Ok::<_, SaveStateError>((
                    thread,
                    exec.thread_pri(thread),
                    exec.pif().evidence_snapshot(),
                    std::array::from_fn::<_, 4, _>(|port| {
                        exec.retained_controller_pak(port).cloned()
                    }),
                ))
            })?;
            self.feed.0.set(None);
            self.input.rewind(saved.poll, Box::new(self.feed.clone()));

            let fresh =
                Executor::new_with_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
            // Dropped outside the executor borrow: the forced unwind releases
            // every guard the coroutine held, including the parked loan.
            drop(with_executor(|exec| std::mem::replace(exec, fresh)));
            THREAD_CONTEXTS.with_borrow_mut(|contexts| contexts.remove(&thread));
            crate::guest_crash::reset_for_session();
            with_executor(|exec| {
                for (port, pak) in paks.into_iter().enumerate() {
                    if let Some(pak) = pak {
                        exec.attach_controller_pak(port, pak);
                    }
                    exec.set_controller_port_state(port, pif.ports[port]);
                    exec.set_controller_input(port, pif.inputs[port]);
                }
            });
            pi::latch_mi_interrupt_mask(0);

            let idle = [0x1000_ffffu32, 0].map(u32::to_be_bytes).concat(); // b .; nop
            let frame = [KSEG0 + STACK, priority as u32]
                .map(u32::to_be_bytes)
                .concat();
            if !recompiled::write_guest_physical(SCRATCH, &idle)
                || !recompiled::write_guest_physical(STACK + 0x10, &frame)
            {
                return Err(SaveStateError::Incompatible("no live rollback program"));
            }
            let mut storage = with_host(|host| {
                host.runtime_rdram = std::ptr::null_mut();
                host.owned_runtime_rdram.take()
            })
            .expect("the installed catalog owns RDRAM");
            let gpr = |address: u32| (KSEG0 + address) as i32 as i64 as u64;
            let mut cpu = fn64_cpu_runtime::RecompContext::new();
            for (register, value) in [
                (4, gpr(HANDLE)),
                (5, u64::from(thread)),
                (6, gpr(SCRATCH)),
                (29, gpr(STACK)),
            ] {
                cpu.set_r(register, value);
            }
            let mut mem = fn64_cpu_runtime::Rdram::new(&mut storage);
            recompiled::os_create_thread(&mut cpu, &mut mem);
            crate::host::install_owned_process_rdram(storage);
            // The boot thread has no guest OSThread object, so this one cannot
            // leave one behind for the scheduler mirror or the poll digest.
            with_host(|host| {
                host.thread_handles.remove(&HANDLE);
                host.thread_handle_vrams.remove(&thread);
                host.thread_guest_ids.remove(&thread);
            });
            // One slice, without `try_run_one_step`: that would also commit
            // device time and publish events of the abandoned timeline.
            with_executor(|exec| {
                exec.start_thread(thread);
                with_rearmed_context(thread, || exec.run_one_step());
                exec.take_pending_time_target();
            });
            crate::guest_crash::ensure_running()
                .map_err(|_| SaveStateError::Incompatible("the replacement CPU crashed"))
        }

        fn restore_parked(
            &self,
            state: LoadableState,
            slot: &Checkpoint,
            saved: &Saved,
        ) -> Result<ControllerPollOrdinal, SaveStateError> {
            self.eligible()?;
            apply_parked(state.0, &slot.rdram)?;
            // Unlike a file load this is the very same catalog and bank.
            with_parked(|_, exit| *exit = saved.exit).expect("checked parked runner");
            self.input.rewind(saved.poll, Box::new(self.feed.clone()));
            invalidate_presentation();
            Ok(saved.poll.next)
        }

        pub fn supply(&self, bundle: InputBundle) -> Result<(), SaveStateError> {
            if bundle.session() != self.session
                || bundle.ports() != self.ports
                || bundle.poll_ordinal() != self.input.checkpoint()?.next
                || self.feed.0.get().is_some()
            {
                return Err(SaveStateError::Incompatible("unexpected rollback input"));
            }
            self.feed.0.set(Some(bundle));
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::recompiled::*;
        use fn64_cpu_runtime::{
            BackedPrecompiledGenerationCatalogV1, BankId, BlockRun, BootCicIdentity, BootContext,
            BootCop0Context, BootRegion, BootTvStandard, CatalogBlockProgramV1, CodeBank, CpuFault,
            CpuFaultKind, GeneratedBankRunner, HostFunctionCatalogV1, InstructionBudget,
            ProgramArtifactIdentity, Rdram, Sha256Digest, BOOT_CONTEXT_SCHEMA_V1,
        };

        const THREAD: u32 = 0xb007;
        const BANK: BankId = BankId::new(0xb007);
        const ENTRY: u32 = 0x8000_2000;
        const FLAG: u32 = 0x3000;
        // Spin until FLAG is set, then jump into an MMIO page.
        const GUEST: [u32; 8] = [
            0x3c08_8000, // lui t0,0x8000
            0x8d09_3000, // lw t1,FLAG(t0)
            0x1120_fffe, // beqz t1,-2
            0,
            0x3c1a_a460, // lui k0,0xa460
            0x0340_0008, // jr k0
            0,
            0,
        ];

        fn withheld(
            at: ExecutionKey,
            _: InstructionBudget,
            _: &mut RecompContext,
            _: &mut Rdram<'_>,
        ) -> BlockRun {
            let kind = CpuFaultKind::MissingAotEntry;
            BlockRun::new(BlockExit::Fault(CpuFault { at, kind }), 0)
        }

        fn boot_context() -> BootContext {
            let rom = with_host(|host| host.installed_rom.unwrap().sha256);
            BootContext {
                schema: BOOT_CONTEXT_SCHEMA_V1.to_string(),
                producer: "fn64-abi rollback restore test".to_string(),
                normalized_rom_sha256: Sha256Digest::from_bytes(rom),
                cic: BootCicIdentity {
                    ipl3_sha256: Sha256Digest::from_bytes([0; 32]),
                },
                region: BootRegion {
                    destination_code: b'E',
                    tv_standard: BootTvStandard::Ntsc,
                },
                entry_pc: ENTRY,
                gprs: [0; 32],
                hi: 0,
                lo: 0,
                cp0: BootCop0Context { registers: [0; 32] },
            }
        }

        fn boot() {
            let code: Vec<u8> = GUEST.iter().flat_map(|word| word.to_be_bytes()).collect();
            let mut rom = vec![0; 0x1000];
            rom[0x100..0x100 + code.len()].copy_from_slice(&code);
            crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
            crate::load_rom(rom.clone());
            with_executor(|exec| {
                *exec = Executor::new_with_kernel_authority(
                    fn64_runtime::KernelAuthority::guest_kernel(),
                );
            });
            let entry = ExecutionKey::new(BANK, GuestPc::new(ENTRY));
            let mut program = fn64_cpu_runtime::BlockProgram::new();
            program
                .register(
                    CodeBank::new(BANK, entry.pc, vec![GUEST[0]]).unwrap(),
                    GeneratedBankRunner::new_with_artifact_identity(
                        BANK,
                        withheld,
                        ProgramArtifactIdentity::new([1; 32]),
                    ),
                )
                .unwrap();
            let program =
                CatalogBlockProgramV1::new(program, entry, InstructionBudget::new(64).unwrap())
                    .unwrap();
            let resolver = CatalogResolverInstallV1::new(
                program,
                HostFunctionCatalogV1::new(Vec::new()).unwrap(),
                ProgramArtifactIdentity::new([2; 32]),
            );
            let generations = BackedPrecompiledGenerationCatalogV1::new(
                fn64_cpu_runtime::PrecompiledGenerationCatalog::new(),
                Vec::new(),
            )
            .unwrap();
            let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
            let mut import = install
                .begin_bootstrap_import_v1(&rom, DEFAULT_RDRAM_SIZE, fn64_runtime::TvType::Ntsc)
                .unwrap();
            import
                .publish_resident_rom_image(0x100, ENTRY, code.len() as u32)
                .unwrap();
            let validated = import.commit().unwrap();
            boot_thread0_validated_catalog_generation_program_with_exact_static_key_withheld_v1(
                validated,
                install,
                entry,
                boot_context(),
                THREAD,
                fn64_runtime::BOOTSTRAP_THREAD_PRIORITY,
            )
            .unwrap();
            let (backend, dpc) = fn64_render_wgpu::WgpuBackend::try_new().unwrap();
            crate::set_render_backend(Box::new(backend), DEFAULT_RDRAM_SIZE);
            crate::set_raw_dpc_session(dpc);
        }

        fn everything() -> impl PartialEq + std::fmt::Debug {
            use sha2::{Digest, Sha256};
            let rdram = read_guest_physical(0, DEFAULT_RDRAM_SIZE as u32).unwrap();
            (
                format!("{:?}", crate::session_crash().unwrap()),
                with_executor(|exec| {
                    (
                        exec.quiet_snapshot(),
                        exec.sole_save_thread(),
                        exec.pif().evidence_snapshot(),
                    )
                }),
                THREAD_CONTEXTS.with_borrow(|contexts| contexts.len()),
                crate::authoritative_controller_poll_ordinal(),
                crate::controller_input_wait(),
                with_host(|host| (host.device_fabric.now(), host.runtime_rdram)),
                <[u8; 32]>::from(Sha256::digest(rdram)),
            )
        }

        #[test]
        fn a_refused_checkpoint_leaves_the_crashed_session_alone() {
            boot();
            let first = ControllerPollOrdinal::new(3);
            let mut machine = Machine::install(
                Readback::MaterializeHostDigest,
                NetplaySessionId::from_bytes([7; 16]),
                ControllerPortSet::from_ports([fn64_runtime::ControllerPort::PORT_1]),
                first,
                1 << 20,
            )
            .unwrap();
            for _ in 0..4 {
                assert!(crate::run_one_step());
            }
            let mut slot = Checkpoint::new(1 << 20);
            machine.capture(&mut slot).unwrap();
            let saved_time = crate::sim_time();

            assert!(write_guest_physical(FLAG, &[0, 0, 0, 1]));
            for _ in 0..64 {
                if crate::session_crash().is_some() {
                    break;
                }
                let _ = crate::try_run_one_step();
            }
            let crashed = everything();

            // A cut-off payload, then whole ones another session made.
            let good = slot.owners.clone();
            let len = slot.saved.as_ref().unwrap().len;
            slot.saved.as_mut().unwrap().len = len - 1;
            assert!(matches!(
                machine.restore(&slot),
                Err(SaveStateError::Malformed(_))
            ));
            assert_eq!(everything(), crashed);

            let mismatches: [fn(&mut SessionState); 2] = [
                |state| state.rdp_work.policy = "another policy".into(),
                |state| state.runner.icache_tags.clear(),
            ];
            for mismatch in mismatches {
                let mut state: SessionState = decode_state(&good[..len]).unwrap();
                mismatch(&mut state);
                let mut bytes = Vec::new();
                state.encode(&mut bytes);
                slot.owners[..bytes.len()].copy_from_slice(&bytes);
                slot.saved.as_mut().unwrap().len = bytes.len();
                assert!(matches!(
                    machine.restore(&slot),
                    Err(SaveStateError::Incompatible(_))
                ));
                assert_eq!(everything(), crashed);
            }

            // Well-formed owners around a renderer part cut after its format.
            let mut state: SessionState = decode_state(&good[..len]).unwrap();
            let gpu = &mut state.renderer.as_mut().unwrap().0;
            assert!(gpu.len() > 4);
            gpu.truncate(4);
            let mut bytes = Vec::new();
            state.encode(&mut bytes);
            slot.owners[..bytes.len()].copy_from_slice(&bytes);
            slot.saved.as_mut().unwrap().len = bytes.len();
            let scratch = DEFAULT_RDRAM_SIZE as u32 - 0x1000;
            let idle_loop = read_guest_physical(scratch, 8).unwrap();
            let refused = machine.restore(&slot);
            assert!(matches!(refused, Err(SaveStateError::Renderer(_))), "{refused:?}");
            assert_eq!(read_guest_physical(scratch, 8).unwrap(), idle_loop);
            assert_eq!(everything(), crashed);

            // The refusals cost nothing: the intact checkpoint still rewinds.
            slot.owners = good;
            slot.saved.as_mut().unwrap().len = len;
            assert_eq!(machine.restore(&slot).unwrap(), first);
            assert!(crate::session_crash().is_none());
            assert_eq!(crate::sim_time(), saved_time);
            for _ in 0..4 {
                assert!(crate::run_one_step());
            }
            crate::teardown_and_reset_session();
            assert!(matches!(
                machine.restore(&slot),
                Err(SaveStateError::Incompatible("the rollback session ended"))
            ));
        }
    }
}
