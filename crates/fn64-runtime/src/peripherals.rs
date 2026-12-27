//! `Peripherals`: VI/SI/RSP host-side hardware-model state, extracted from
//! `Executor` so the executor's own surface stays scheduling + queues +
//! timers + the single `inject_event` door.
//!
//! ## Why this split, and why now
//!
//! Before this module existed, `Executor` directly owned `vi: ViState`,
//! `retrace: Option<RetraceSchedule>`, `pif: PifModel`, and `tasks: TaskLog`,
//! with every VI/SI/RSP-facing method (`vi_set_mode`, `vi_swap_buffer`,
//! `pif()`, `submit_task`, `arm_retrace`, etc.) implemented directly as
//! `impl Executor` methods that touched those fields. That made `Executor`
//! a god-object: scheduling/queue/timer logic (its actual job, per
//! `docs/DESIGN.md` section 2) sat in the same `impl` block, and often the
//! same file region, as VI mode-setting and PIF-probe formatting, which have
//! nothing to do with the single-runnable-coroutine invariant `Executor`
//! exists to enforce.
//!
//! This is a **pure structural move, zero behavior change**: every method
//! below has the exact same body it had as an `Executor` method (same field
//! reads/writes, same trace-recording call shape), just relocated. `Executor`
//! now holds one `peripherals: Peripherals` field and re-exposes the same
//! public methods as thin one-line delegations (see `executor.rs`'s "VI"/
//! "SI/PIF"/"RSP task submission" sections) -- callers in `fn64-abi` did not
//! change at all, which is the point: the ABI surface this crate promises
//! (`docs/DESIGN.md` section 1: "fn64-abi... every symbol here is a
//! signature-and-marshalling adapter") is unaffected by where the
//! implementation actually lives.
//!
//! `event_table` (the general `osSetEventMesg`-populated `OS_EVENT_*` ->
//! `(queue, msg)` table) deliberately STAYS on `Executor`, not here: it is
//! genuinely shared scheduling machinery (both a guest `osSetEventMesg`
//! registration and the VI retrace ticker's `OS_EVENT_VI` lookup go through
//! it, and `inject_event`'s `ExternalEvent::OsEvent` arm is peripheral-
//! agnostic -- it has no idea whether a given event code "belongs" to VI, SI,
//! or something else entirely). Moving it here would just relocate the
//! god-object problem one file over; it belongs with the run queue/blocked-
//! list machinery it's peered with in `Executor`.
//!
//! Trace recording (`TraceLog`) also stays on `Executor`: it needs
//! `sim_time`, which is `Executor`'s virtual clock, not a peripheral's own
//! state. `Peripherals`' methods that used to also call
//! `self.trace.record(...)` (`vi_swap_buffer`, `submit_task`) now return the
//! plain data the caller needs to record that same event itself -- see each
//! method's doc comment for the exact shape carried over.

use crate::device::Cycles;
use crate::pfs::{ControllerPak, ControllerPakEvidenceSnapshot, ControllerPakState};
use crate::rdram::RdramAddr;
use crate::rsp::{OsTaskHeader, RawKickAdmission, TaskLog};
use crate::si::{
    PifEvidenceSnapshot, PifModel, PortAccessory, PortState, RumbleError, SwapAccessory,
};
use crate::EmulatedInstant;
use crate::transfer_pak::{
    HostUnixNanos, Mbc3BatteryMetadata, Mbc3BatteryRestore, TransferPak, TransferPakError,
    TransferPakEvidenceSnapshot,
};
use crate::vi::{RetraceSchedule, RetraceScheduleEvidenceSnapshot, ViEvidenceSnapshot, ViState};
use crate::voice::{VoiceEvidenceSnapshot, VoiceUnit};

/// Controller/accessory family whose successful guest operation reached the
/// authoritative ABI/device boundary. This is historical release evidence,
/// not future device state, so it is intentionally absent from
/// [`PeripheralsEvidenceSnapshot`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ControllerOperationDevice {
    StandardController,
    RumblePak,
    TransferPak,
    VoiceRecognitionUnit,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ControllerOperationKind {
    Read,
    Write,
    Control,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ControllerOperationEvent {
    pub at: Cycles,
    pub port: u8,
    pub device: ControllerOperationDevice,
    pub operation: ControllerOperationKind,
}

/// VI (video interface) + SI/PIF (controller probe) + RSP (task submission)
/// host-side hardware-model state. See module doc for why these three are
/// grouped: they are the peripherals `docs/DESIGN.md` section 1/2 describes
/// as host-driven models with no coroutine of their own, as distinct from
/// `Executor`'s scheduling/queue/timer state.
#[derive(Default)]
pub struct Peripherals {
    /// VI hardware state (mode/features/y-scale/blanked/last-swapped
    /// framebuffer) -- see `vi.rs` module doc.
    vi: ViState,
    /// The periodic retrace ticker, driving `OS_EVENT_VI` delivery from
    /// `Executor::advance_time`. `None` until a host driver calls
    /// `arm_retrace`/`fn64-shell` picks a real interval -- no default
    /// interval is invented here (see `vi.rs`'s "not a hardware timing
    /// model" note); a boot harness that never arms it simply never
    /// receives VI retrace events, an honest state rather than a fabricated
    /// default NTSC constant.
    retrace: Option<RetraceSchedule>,
    /// Minimal SI/PIF controller-probe model (`si.rs`).
    pif: PifModel,
    /// Persistent physical images and bank latches for attached Controller Paks.
    controller_paks: [Option<ControllerPak>; 4],
    /// Persistent Transfer Pak register and inserted-cartridge state.
    transfer_paks: [Option<TransferPak>; 4],
    /// Persistent state for ports configured with Voice hardware.
    voice_units: [Option<VoiceUnit>; 4],
    /// RSP task submissions observed (`rsp.rs`).
    tasks: TaskLog,
}

/// Complete future-affecting evidence view of the executor-owned peripheral
/// state. Accessory slots are retained independently of current port identity:
/// detaching and later reattaching an accessory restores the same modeled
/// object, so hashing only active accessors would omit real future state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeripheralsEvidenceSnapshot {
    pub vi: ViEvidenceSnapshot,
    pub retrace: Option<RetraceScheduleEvidenceSnapshot>,
    pub pif: PifEvidenceSnapshot,
    pub controller_paks: [Option<ControllerPakEvidenceSnapshot>; 4],
    pub transfer_paks: [Option<TransferPakEvidenceSnapshot>; 4],
    pub voice_units: [Option<VoiceEvidenceSnapshot>; 4],
}

/// What `Peripherals::advance_retrace` found this tick -- the caller
/// (`Executor::advance_time`) still owns actually delivering these through
/// `inject_event`/`deliver_or_enqueue`, since delivery needs executor-owned
/// queue/blocked-list state `Peripherals` has no access to (by design --
/// see module doc).
pub struct RetraceTick {
    /// How many `OS_EVENT_VI` retrace ticks fired this call (see
    /// `RetraceSchedule::advance`'s doc comment for why this can be >1).
    pub event_vi_ticks: u32,
}

/// Saved peripheral state. Controller presence and live input belong to the
/// host. Rumble status is guest-readable. [`TaskLog`] is diagnostic.
/// `accessories` refuses a session with another accessory, and carries how far
/// the game has got with a swapped one. A Controller Pak the player has put
/// aside is the host's alone and is not saved.
#[derive(Clone)]
pub struct PeripheralsState {
    vi: ViState,
    retrace: Option<RetraceSchedule>,
    accessories: [PortAccessory; 4],
    controller_paks: [Option<ControllerPakState>; 4],
}
crate::state_struct!(PeripheralsState { vi, retrace, accessories, controller_paks });

impl PeripheralsState {
    pub(crate) fn controller_pak_image(&self, port: usize) -> Option<&[u8]> {
        self.controller_paks[port].as_ref().map(ControllerPakState::image)
    }
}

impl Peripherals {
    pub(crate) fn save_blocker(&self) -> Option<&'static str> {
        let Self {
            vi: _,
            retrace: _,
            pif: _,
            controller_paks: _,
            transfer_paks,
            voice_units,
            tasks: _,
        } = self;
        (transfer_paks.iter().any(Option::is_some) || voice_units.iter().any(Option::is_some))
            .then_some("a Transfer Pak or Voice unit is attached")
    }

    /// Why this session cannot take `state`: the game would find an accessory
    /// its memory does not know, or a pak would get another pak's bytes.
    pub(crate) fn accessory_mismatch(&self, state: &PeripheralsState) -> Option<&'static str> {
        use PortState::{Absent, StandardControllerControllerPak as Pak};
        (0..4).find_map(|port| match (
            state.accessories[port].chosen(),
            self.pif.accessory(port).chosen(),
        ) {
            (saved, live) if saved == live => None,
            (Pak, _) => Some(
                "it was made with a Controller Pak, and this game is running without one. Turn on \
                 this game's Controller Pak and start the game again to load it",
            ),
            (_, Pak) => Some(
                "it was made without a Controller Pak, and this game is running with one. Turn off \
                 this game's Controller Pak and start the game again to load it",
            ),
            (Absent, _) | (_, Absent) => None,
            _ => Some("it was made with another controller accessory"),
        })
    }

    pub(crate) fn save_state(&self) -> PeripheralsState {
        PeripheralsState {
            vi: self.vi,
            retrace: self.retrace,
            accessories: std::array::from_fn(|port| self.pif.accessory(port)),
            controller_paks: std::array::from_fn(|port| {
                (self.pif.accessory(port).chosen() == PortState::StandardControllerControllerPak)
                    .then(|| self.controller_paks[port].as_ref())
                    .flatten()
                    .map(ControllerPak::save_state)
            }),
        }
    }

    pub(crate) fn load_state(&mut self, state: PeripheralsState) {
        self.vi = state.vi;
        self.retrace = state.retrace;
        for (port, saved) in state.accessories.into_iter().enumerate() {
            // `accessory_mismatch` leaves only differences that are the host's.
            if saved.chosen() == self.pif.accessory(port).chosen() {
                self.pif.restore_accessory(port, saved);
            }
        }
        for (mounted, saved) in self.controller_paks.iter_mut().zip(state.controller_paks) {
            // The host keeps a pak the state does not hold.
            if let Some(saved) = saved {
                *mounted = Some(ControllerPak::from_save_state(saved, mounted.as_ref()));
            }
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn evidence_snapshot(&self) -> PeripheralsEvidenceSnapshot {
        PeripheralsEvidenceSnapshot {
            vi: self.vi.evidence_snapshot(),
            retrace: self
                .retrace
                .as_ref()
                .map(RetraceSchedule::evidence_snapshot),
            pif: self.pif.evidence_snapshot(),
            controller_paks: std::array::from_fn(|port| {
                self.controller_paks[port]
                    .as_ref()
                    .map(ControllerPak::evidence_snapshot)
            }),
            transfer_paks: std::array::from_fn(|port| {
                self.transfer_paks[port]
                    .as_ref()
                    .map(TransferPak::evidence_snapshot)
            }),
            voice_units: std::array::from_fn(|port| {
                self.voice_units[port]
                    .as_ref()
                    .map(VoiceUnit::evidence_snapshot)
            }),
        }
    }

    // ---- VI (video interface) -------------------------------------------

    pub fn vi(&self) -> &ViState {
        &self.vi
    }

    pub fn vi_set_mode(&mut self, mode_ptr: u32) {
        self.vi.set_mode(mode_ptr);
    }

    pub fn vi_set_special_features(&mut self, features: u32) {
        self.vi.set_special_features(features);
    }

    pub fn vi_set_y_scale(&mut self, scale: f32) {
        self.vi.set_y_scale(scale);
    }

    pub fn vi_set_x_scale(&mut self, scale: f32) {
        self.vi.set_x_scale(scale);
    }

    /// `osViSetEvent(mq, msg, retraceCount)` -- see `ViState::set_event`'s
    /// doc comment for why this is a separate delivery path from
    /// `osSetEventMesg`.
    pub fn vi_set_event(
        &mut self,
        mq_addr: RdramAddr,
        msg: crate::mesgqueue::Mesg,
        retrace_count: u32,
    ) {
        self.vi.set_event(mq_addr, msg, retrace_count);
    }

    pub fn vi_set_black(&mut self, active: bool) {
        self.vi.set_black(active);
    }

    pub fn vi_set_fade(&mut self, active: bool, factor: u16) {
        self.vi.set_fade(active, factor);
    }

    pub fn vi_set_repeat_line(&mut self, active: bool) {
        self.vi.set_repeat_line(active);
    }

    /// `osViSwapBuffer(frameBufPtr)`. Returns the newly-current framebuffer
    /// address, matching `Executor::vi_swap_buffer`'s previous return shape
    /// exactly -- the caller (`Executor`) still records the shared
    /// `TaskSubmit` trace event itself (see module doc: trace recording
    /// needs `sim_time`, which lives on `Executor`, not here).
    pub fn vi_swap_buffer(&mut self, frame_buf: RdramAddr) -> RdramAddr {
        self.vi.swap_buffer(frame_buf);
        frame_buf
    }

    pub fn vi_latch_retrace(&mut self) -> bool {
        self.vi.latch_retrace()
    }

    pub fn vi_manager_target_for_retrace(&mut self) -> Option<(u32, u32)> {
        self.vi.manager_target_for_retrace()
    }

    /// Arm the standalone compatibility VI ticker at `interval` virtual-time
    /// units per field. Integrated device execution instead derives timing
    /// from a typed television standard and the live VI timing registers.
    pub fn arm_retrace(&mut self, interval: u64) {
        self.retrace = Some(RetraceSchedule::new(interval));
    }

    pub fn retrace_armed(&self) -> bool {
        self.retrace.is_some()
    }

    /// Advance the retrace ticker to `now`, if armed. Returns `None` if
    /// never armed (matching `Executor::advance_time`'s prior "no `if let
    /// Some(sched)`, nothing happens" behavior exactly), else the tick
    /// counts the caller needs to actually deliver (see `RetraceTick`'s doc
    /// comment for why delivery itself stays the caller's job).
    pub fn advance_retrace(&mut self, now: u64) -> Option<RetraceTick> {
        let sched = self.retrace.as_mut()?;
        let event_vi_ticks = sched.advance(now);
        Some(RetraceTick { event_vi_ticks })
    }

    // ---- SI/PIF (controller probe) ---------------------------------------

    pub fn pif(&self) -> &PifModel {
        &self.pif
    }

    /// Feed a controller's live button/stick state for `port` -- the host
    /// side of the input seam (see `si::PifModel::set_input`). A subsequent
    /// `osContGetReadData` for that port reflects it.
    pub fn set_controller_input(&mut self, port: usize, input: crate::si::ContInput) {
        self.pif.set_input(port, input);
    }

    pub fn set_controller_port_state(&mut self, port: usize, state: PortState) {
        self.pif.set_port_state(port, state);
        if matches!(state, PortState::StandardControllerControllerPak)
            && self.controller_paks[port].is_none()
        {
            self.controller_paks[port] = Some(ControllerPak::new());
        }
        if matches!(state, PortState::StandardControllerTransferPak)
            && self.transfer_paks[port].is_none()
        {
            self.transfer_paks[port] = Some(TransferPak::new());
        }
        if matches!(state, PortState::VoiceRecognitionUnit) && self.voice_units[port].is_none() {
            self.voice_units[port] = Some(VoiceUnit::new());
        }
    }

    /// Install one host-configured Controller Pak and make it the active
    /// accessory on `port`. Capacity is carried by the Pak's validated bank
    /// count rather than a compile-time game setting.
    pub fn attach_controller_pak(&mut self, port: usize, pak: ControllerPak) {
        self.pif
            .set_port_state(port, PortState::StandardControllerControllerPak);
        self.controller_paks[port] = Some(pak);
    }

    /// See [`PifModel::remove_accessory`]. A Controller Pak stays retained
    /// with its bytes and loses its bank latch, like an unpowered one. One about
    /// to go in must already be retained: a swap never makes a blank one.
    pub fn remove_accessory(&mut self, port: usize, insert: SwapAccessory, since: EmulatedInstant) {
        assert!(
            insert != SwapAccessory::ControllerPak || self.controller_paks[port].is_some(),
            "controller port {port} has no Controller Pak to insert"
        );
        self.pif.remove_accessory(port, insert, since);
        if let Some(pak) = &mut self.controller_paks[port] {
            pak.power_off();
        }
    }

    /// See [`PifModel::insert_accessory`].
    pub fn insert_accessory(&mut self, port: usize) {
        self.pif.insert_accessory(port);
    }

    pub fn identify_controller(&mut self, port: usize) -> [u8; 3] {
        self.pif.identify(port)
    }

    pub fn init_motor(&mut self, port: usize) -> Result<(), RumbleError> {
        self.pif.init_motor(port)
    }

    pub fn set_rumble_unlocked(&mut self, port: usize, unlocked: bool) {
        self.pif.set_rumble_unlocked(port, unlocked);
    }

    pub fn set_rumble(&mut self, port: usize, active: bool) -> Result<(), RumbleError> {
        self.pif.set_rumble(port, active)
    }

    pub fn controller_pak(&self, port: usize) -> Option<&ControllerPak> {
        if !matches!(
            self.pif.port_state(port),
            PortState::StandardControllerControllerPak
        ) {
            return None;
        }
        self.controller_paks.get(port)?.as_ref()
    }

    pub fn controller_pak_mut(&mut self, port: usize) -> Option<&mut ControllerPak> {
        if !matches!(
            self.pif.port_state(port),
            PortState::StandardControllerControllerPak
        ) {
            return None;
        }
        self.controller_paks.get_mut(port)?.as_mut()
    }

    pub fn retained_controller_pak(&self, port: usize) -> Option<&ControllerPak> {
        self.controller_paks.get(port)?.as_ref()
    }

    /// Persist the retained Pak slot even when its controller is disconnected.
    pub(crate) fn retained_controller_pak_mut(
        &mut self,
        port: usize,
    ) -> Option<&mut ControllerPak> {
        self.controller_paks.get_mut(port)?.as_mut()
    }

    pub fn transfer_pak(&self, port: usize) -> Option<&TransferPak> {
        if !matches!(
            self.pif.port_state(port),
            PortState::StandardControllerTransferPak
        ) {
            return None;
        }
        self.transfer_paks.get(port)?.as_ref()
    }

    pub fn transfer_pak_mut(&mut self, port: usize) -> Option<&mut TransferPak> {
        if !matches!(
            self.pif.port_state(port),
            PortState::StandardControllerTransferPak
        ) {
            return None;
        }
        self.transfer_paks.get_mut(port)?.as_mut()
    }

    /// Advance every retained Transfer Pak cartridge, including an accessory
    /// temporarily detached from its controller port: MBC3's battery-backed
    /// oscillator is independent of both N64 controller and Pak power.
    pub fn advance_transfer_paks_to(&mut self, now: Cycles) {
        for pak in self.transfer_paks.iter_mut().flatten() {
            pak.advance_to(now);
        }
    }

    pub fn insert_transfer_pak_cartridge(
        &mut self,
        port: usize,
        rom: Vec<u8>,
        ram: Option<Vec<u8>>,
    ) -> Result<(), TransferPakError> {
        self.transfer_pak_mut(port)
            .unwrap_or_else(|| panic!("no Transfer Pak attached to controller port {port}"))
            .insert_cartridge(rom, ram)
    }

    pub fn insert_transfer_pak_cartridge_with_battery(
        &mut self,
        port: usize,
        rom: Vec<u8>,
        ram: Option<Vec<u8>>,
        restore: Option<Mbc3BatteryRestore>,
    ) -> Result<(), TransferPakError> {
        self.transfer_pak_mut(port)
            .unwrap_or_else(|| panic!("no Transfer Pak attached to controller port {port}"))
            .insert_cartridge_with_battery(rom, ram, restore)
    }

    pub fn checkpoint_transfer_pak_battery(
        &mut self,
        port: usize,
        now: Cycles,
        checkpoint: HostUnixNanos,
    ) -> Result<Option<Mbc3BatteryMetadata>, TransferPakError> {
        self.transfer_pak_mut(port)
            .unwrap_or_else(|| panic!("no Transfer Pak attached to controller port {port}"))
            .checkpoint_mbc3_battery(now, checkpoint)
    }

    pub fn voice_unit_mut(&mut self, port: usize) -> Option<&mut VoiceUnit> {
        if !matches!(self.pif.port_state(port), PortState::VoiceRecognitionUnit) {
            return None;
        }
        self.voice_units.get_mut(port)?.as_mut()
    }

    pub fn voice_unit(&self, port: usize) -> Option<&VoiceUnit> {
        if !matches!(self.pif.port_state(port), PortState::VoiceRecognitionUnit) {
            return None;
        }
        self.voice_units.get(port)?.as_ref()
    }

    // ---- RSP task submission -----------------------------------------------

    pub fn task_log(&self) -> &TaskLog {
        &self.tasks
    }

    /// Record the complete task header at the synchronous `osSpTaskLoad`
    /// admission boundary. The executor emits its lighter `TaskSubmit` trace
    /// only when `osSpTaskStartGo` actually kicks the admitted task.
    pub fn admit_task(&mut self, header: OsTaskHeader) {
        self.tasks.record(header);
    }

    pub fn record_shim_task_start(&mut self, header: &OsTaskHeader) {
        self.tasks.record_shim_start(header);
    }

    pub fn record_raw_kick(&mut self, header: &OsTaskHeader, admission: RawKickAdmission) {
        self.tasks.record_raw_kick(header, admission);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pfs::PfsKey;

    #[test]
    fn evidence_retains_detached_accessories_and_all_controller_state() {
        let mut peripherals = Peripherals::new();
        peripherals.set_controller_input(
            0,
            crate::si::ContInput {
                button: 0x9000,
                stick_x: -12,
                stick_y: 34,
            },
        );

        peripherals.set_controller_port_state(0, PortState::StandardControllerControllerPak);
        peripherals
            .controller_pak_mut(0)
            .unwrap()
            .allocate(
                PfsKey {
                    company_code: 1,
                    game_code: 2,
                    game_name: [3; 16],
                    ext_name: [4; 4],
                },
                256,
            )
            .unwrap();

        peripherals.set_controller_port_state(0, PortState::StandardControllerTransferPak);
        let mut rom = vec![0xff; 0x8000];
        rom[0x147] = 0;
        rom[0x149] = 0;
        peripherals
            .insert_transfer_pak_cartridge(0, rom, None)
            .unwrap();

        peripherals.set_controller_port_state(0, PortState::VoiceRecognitionUnit);
        peripherals.voice_unit_mut(0).unwrap().initialize();
        peripherals.set_controller_port_state(0, PortState::Absent);

        let snapshot = peripherals.evidence_snapshot();
        assert_eq!(snapshot.pif.ports[0], PortState::Absent);
        assert_eq!(snapshot.pif.inputs[0].button, 0x9000);
        assert!(snapshot.controller_paks[0].is_some());
        assert!(snapshot.controller_paks[0].as_ref().unwrap().notes[0].is_some());
        assert!(snapshot.transfer_paks[0]
            .as_ref()
            .unwrap()
            .cartridge
            .is_some());
        assert!(snapshot.voice_units[0].as_ref().unwrap().initialized);
    }

    const PAK: PortState = PortState::StandardControllerControllerPak;
    const RUMBLE: PortState = PortState::StandardControllerRumblePak;

    fn with_pak_and(state: PortState) -> Peripherals {
        let mut peripherals = Peripherals::new();
        peripherals.set_controller_port_state(0, PAK);
        peripherals.set_controller_port_state(0, state);
        peripherals
    }

    fn mark_pak(peripherals: &mut Peripherals, byte: u8) {
        peripherals.controller_paks[0]
            .as_mut()
            .unwrap()
            .raw_write_block(0x4000, &[byte; crate::pfs::PFS_BLOCK_SIZE])
            .unwrap();
    }

    fn pak_byte(peripherals: &Peripherals) -> u8 {
        peripherals.controller_paks[0].as_ref().unwrap().raw_image()[0x4000]
    }

    fn reload(peripherals: &mut Peripherals, state: &PeripheralsState) {
        assert_eq!(peripherals.accessory_mismatch(state), None);
        peripherals.load_state(state.clone());
    }

    #[test]
    fn a_save_state_resumes_a_swap_where_it_was_made() {
        let at = EmulatedInstant::new(7);
        for (from, insert) in [
            (PAK, SwapAccessory::RumblePak),
            (RUMBLE, SwapAccessory::ControllerPak),
        ] {
            let mut live = with_pak_and(from);
            live.remove_accessory(0, insert, at);
            let empty = live.save_state();
            live.insert_accessory(0);
            let unread = live.save_state();
            for _ in 0..3 {
                reload(&mut live, &unread);
                let again = live.save_state();
                reload(&mut live, &again);
            }
            assert_eq!(live.identify_controller(0), [0x05, 0x00, 0x03]);
            assert_eq!(live.identify_controller(0), [0x05, 0x00, 0x01]);

            reload(&mut live, &empty);
            assert_eq!(
                live.pif().accessory_link(0),
                crate::si::AccessoryLink::Removed { insert, since: at }
            );
            assert_eq!(live.identify_controller(0), [0x05, 0x00, 0x02]);
            live.insert_accessory(0);
            assert_eq!(live.pif().port_state(0), insert.port_state());
            assert_eq!(live.identify_controller(0), [0x05, 0x00, 0x03]);

            reload(&mut live, &unread);
            assert_eq!(live.identify_controller(0), [0x05, 0x00, 0x03]);
        }
    }

    #[test]
    fn a_save_state_records_whether_a_swapped_motor_was_ready() {
        let mut live = with_pak_and(PAK);
        live.remove_accessory(0, SwapAccessory::RumblePak, EmulatedInstant::ZERO);
        live.insert_accessory(0);
        live.identify_controller(0);
        let seen = live.save_state();
        live.init_motor(0).unwrap();
        live.set_rumble(0, true).unwrap();
        use crate::state_codec::{decode_state, encode_state};
        let ready = decode_state(&encode_state(&live.save_state())).unwrap();

        reload(&mut live, &ready);
        assert!(live.pif().rumble_active(0), "the same accessory runs on");
        reload(&mut live, &seen);
        assert!(!live.pif().motor_ready(0));
        assert!(!live.pif().rumble_unlocked(0));
        assert!(!live.pif().rumble_active(0));
        reload(&mut live, &ready);
        assert!(live.pif().rumble_unlocked(0));
        assert!(live.pif().rumble_active(0));
        assert!(live.pif().motor_ready(0));
    }

    /// The pak in a save state belongs to the controller it was saved in. One
    /// the player has put aside keeps its newer bytes.
    #[test]
    fn only_the_chosen_pak_is_saved_and_a_swap_never_mixes_two_sessions() {
        let mut live = with_pak_and(PAK);
        mark_pak(&mut live, 1);
        let with_pak = live.save_state();
        live.remove_accessory(0, SwapAccessory::RumblePak, EmulatedInstant::ZERO);
        let leaving = live.save_state();
        assert!(leaving.controller_pak_image(0).is_none());
        assert!(live.accessory_mismatch(&with_pak).is_some());
        live.insert_accessory(0);
        assert!(live.save_state().controller_pak_image(0).is_none());
        assert!(live.accessory_mismatch(&with_pak).is_some());
        mark_pak(&mut live, 2);
        reload(&mut live, &leaving);
        assert_eq!(pak_byte(&live), 2);
        live.insert_accessory(0);

        live.remove_accessory(0, SwapAccessory::ControllerPak, EmulatedInstant::ZERO);
        assert!(live.accessory_mismatch(&leaving).is_some());
        let arriving = live.save_state();
        assert_eq!(arriving.controller_pak_image(0).unwrap()[0x4000], 2);
        live.insert_accessory(0);
        mark_pak(&mut live, 3);
        reload(&mut live, &arriving);
        assert_eq!(pak_byte(&live), 2);

        // A swap that waits for the pak to go quiet sees a load that changed it.
        let writes = |live: &Peripherals| live.retained_controller_pak(0).unwrap().writes();
        let before = writes(&live);
        reload(&mut live, &with_pak);
        assert_eq!(pak_byte(&live), 1);
        assert_eq!(writes(&live), before + 1);
        reload(&mut live, &with_pak);
        assert_eq!(writes(&live), before + 1);
        assert_eq!(live.pif().port_state(0), PAK);
        assert_eq!(live.identify_controller(0), [0x05, 0x00, 0x01]);
    }
}
