//! SI/PIF controller and accessory model.
//!
//! ## Provenance
//!
//! Public libultra manual (Controller Manager section: `osContInit`,
//! `osContStartQuery`/`osContGetQuery` PIF-format probe response,
//! `osContStartReadData`/`osContGetReadData` button/stick response) plus
//! N64 hardware public documentation of the PIF RAM command-byte protocol
//! (0xFF status-query command -> 3-byte response
//! `[type_hi, type_lo, status]`; 0x01 read-buttons command -> 4-byte
//! response). No GPL runtime SI/PIF implementation was read.
//!
//! ## Scope
//!
//! A single port (port 0) defaults to
//! present with a standard N64 controller (`CONT_TYPE_STANDARD = 0x0500`)
//! and no accessory (status byte clears `CONT_CARD_ON`/pak-present bits);
//! ports 1-3 report not-present (status byte's `CONT_ABSENT` bit set), which
//! is the documented PIF response for an empty port. Controller Manager
//! query/read calls encode their active channel prefix into this same 64-byte
//! PIF command format; the device executes it only at the timed SI deadline,
//! so the completed PIF RAM image is the sole result later getters decode.
//! `osContStartReadData`'s default button/stick response is "everything
//! neutral, no buttons held" -- a real, honest idle-controller state, not a
//! fabricated button-mash.
//!
//! This module has no host input-device polling of its own (that's
//! `fn64-shell`'s wave-5 concern per `docs/DESIGN.md` section 1) -- it is
//! the PIF-format RESPONSE SHAPE only, parameterized by which ports are
//! "connected". Hosts can explicitly attach a Controller Pak, Rumble Pak, or
//! Transfer Pak; query responses and accessory state then share this one
//! typed port identity rather than independently claiming incompatible
//! hardware.

use crate::EmulatedInstant;

/// PIF-format controller-type response for a standard N64 controller (no
/// Controller Pak, no Rumble Pak accessory) -- the public libultra manual's
/// documented `CONT_TYPE_STANDARD` constant, high byte first per PIF wire
/// order.
pub const CONT_TYPE_STANDARD: u16 = 0x0500;

/// Status byte bits (public libultra manual, `contquery.h`/`libultra.h`
/// documented constants): `CONT_CARD_ON` (accessory present) and
/// `CONT_ABSENT` (no controller in this port at all).
pub const CONT_CARD_ON: u8 = 0x01;
/// The accessory was pulled out. Set alone while the slot is empty, and
/// together with [`CONT_CARD_ON`] after a reinsertion the game has not yet
/// identified (libdragon `JOYBUS_IDENTIFY_STATUS_ACCESSORY_ABSENT`/`_CHANGED`).
pub const CONT_CARD_PULL: u8 = 0x02;
pub const CONT_ABSENT: u8 = 0x80;

/// One port's controller/accessory identity. Keeping accessory type in the
/// enum makes it impossible for a port to simultaneously answer "Rumble Pak"
/// to motor access and "no pak" to a controller status query.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PortState {
    StandardControllerNoPak,
    StandardControllerControllerPak,
    StandardControllerRumblePak,
    StandardControllerTransferPak,
    VoiceRecognitionUnit,
    Absent,
}

crate::state_enum!(PortState {
    0 => StandardControllerNoPak,
    1 => StandardControllerControllerPak,
    2 => StandardControllerRumblePak,
    3 => StandardControllerTransferPak,
    4 => VoiceRecognitionUnit,
    5 => Absent,
});

/// An accessory a player can swap into a running session's controller.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SwapAccessory {
    ControllerPak,
    RumblePak,
}

impl SwapAccessory {
    pub const fn port_state(self) -> PortState {
        match self {
            Self::ControllerPak => PortState::StandardControllerControllerPak,
            Self::RumblePak => PortState::StandardControllerRumblePak,
        }
    }
}

/// What the game knows about the accessory slot of one controller.
///
/// Provenance: ares (ISC) `n64/controller/gamepad/gamepad.cpp` latches every
/// accessory change until the next identify command and refuses accessory reads
/// and writes until then. The motor rule is the libultra manual's
/// `osMotorStart` page and programming manual section 26.4.4.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum AccessoryLink {
    /// Host configuration, not a swap. Keeps the boot-time status answers:
    /// `0` for an empty slot and [`CONT_CARD_ON`] for an accessory.
    #[default]
    Wired,
    /// A swap emptied the slot at `since`, and `insert` goes in next.
    Removed {
        insert: SwapAccessory,
        since: EmulatedInstant,
    },
    /// A swap filled the slot and no identify command has run since.
    Unidentified,
    /// The game has seen the inserted accessory. `motor_ready` once
    /// `osMotorInit` has run for this insertion.
    Identified { motor_ready: bool },
}

crate::state_enum!(SwapAccessory {
    0 => ControllerPak,
    1 => RumblePak,
});
crate::state_enum!(AccessoryLink {
    0 => Wired,
    1 => Removed { insert insert, since since },
    2 => Unidentified,
    3 => Identified { motor_ready motor_ready },
});

/// One port as a save state records it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct PortAccessory {
    state: PortState,
    link: AccessoryLink,
    unlocked: bool,
    motor_on: bool,
}
crate::state_struct!(PortAccessory {
    state,
    link,
    unlocked,
    motor_on
});

impl PortAccessory {
    /// The accessory the player has given this port: the one in the slot, or
    /// the one a swap is about to insert.
    pub(crate) const fn chosen(self) -> PortState {
        match self.link {
            AccessoryLink::Removed { insert, .. } => insert.port_state(),
            AccessoryLink::Wired
            | AccessoryLink::Unidentified
            | AccessoryLink::Identified { .. } => self.state,
        }
    }
}

/// Guest-visible failure classes for Rumble Pak initialization/access.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RumbleError {
    NoPak,
    WrongDevice,
}

/// A single controller's live button/stick state -- the four values a real
/// `osContGetReadData` read-buttons response carries, in the game-visible
/// `OSContPad` layout (`oot-decomp/include/ultra64/controller.h:127`:
/// `button` u16, `stick_x`/`stick_y` s8, `errno` u8). This is the input SEAM:
/// a host harness (`fn64-shell`, or a scripted boot harness) writes this and
/// the PIF read-data response reflects it, without the SI/PIF protocol-
/// formatting code below needing to know where the bytes came from. Defaults
/// to a genuinely idle controller (no buttons, sticks centered) so an
/// un-driven boot sees an honest neutral pad, not a fabricated input.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ContInput {
    /// The 16 N64 face/shoulder/dpad button bits (`OSContPad.button`), high
    /// byte first per the PIF wire order the read-data response uses.
    pub button: u16,
    /// Analog stick X, signed (`OSContPad.stick_x`), centered at 0.
    pub stick_x: i8,
    /// Analog stick Y, signed (`OSContPad.stick_y`), centered at 0.
    pub stick_y: i8,
}

impl ContInput {
    /// Four-byte Joybus read-buttons response in PIF wire order.
    pub fn read_data_response(self) -> [u8; 4] {
        let [bhi, blo] = self.button.to_be_bytes();
        [bhi, blo, self.stick_x as u8, self.stick_y as u8]
    }
}

/// Future-affecting controller identities, input, and motor state retained by
/// the executor-owned PIF model. This is a release-evidence projection, not a
/// Joybus response packet: all four physical slots remain represented even
/// when a port is absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PifEvidenceSnapshot {
    pub ports: [PortState; 4],
    pub inputs: [ContInput; 4],
    pub rumble_on: [bool; 4],
    pub rumble_unlocked: [bool; 4],
    pub accessory_links: [AccessoryLink; 4],
}

impl PifEvidenceSnapshot {
    /// The accessory links, when a swap has touched any port. Encoders write
    /// them only then, so a session without a swap keeps its evidence bytes.
    pub fn swapped_accessory_links(&self) -> Option<&[AccessoryLink; 4]> {
        (self.accessory_links != [AccessoryLink::Wired; 4]).then_some(&self.accessory_links)
    }
}

/// The minimal PIF/SI model: which of the 4 controller ports are populated.
/// Per the task ("minimal PIF model reporting one standard controller, no
/// pak"), port 0 defaults to `StandardControllerNoPak`, ports 1-3 to
/// `Absent` -- the smallest configuration that answers "what does the game
/// see when it probes" honestly for a single-player boot.
#[derive(Copy, Clone, Debug)]
pub struct PifModel {
    ports: [PortState; 4],
    /// Live button/stick state per port -- what `read_data_response` returns.
    /// The input seam: a host harness sets these (`set_input`) and the game's
    /// `osContGetReadData` sees them. Ports with no controller keep the idle
    /// default, which is inert anyway (the game checks `errno`/absence first).
    inputs: [ContInput; 4],
    rumble_on: [bool; 4],
    rumble_unlocked: [bool; 4],
    accessory_links: [AccessoryLink; 4],
}

impl Default for PifModel {
    fn default() -> Self {
        PifModel {
            ports: [
                PortState::StandardControllerNoPak,
                PortState::Absent,
                PortState::Absent,
                PortState::Absent,
            ],
            inputs: [ContInput::default(); 4],
            rumble_on: [false; 4],
            rumble_unlocked: [false; 4],
            accessory_links: [AccessoryLink::Wired; 4],
        }
    }
}

impl PifModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn evidence_snapshot(&self) -> PifEvidenceSnapshot {
        PifEvidenceSnapshot {
            ports: self.ports,
            inputs: self.inputs,
            rumble_on: self.rumble_on,
            rumble_unlocked: self.rumble_unlocked,
            accessory_links: self.accessory_links,
        }
    }

    pub fn port_state(&self, port: usize) -> PortState {
        self.ports.get(port).copied().unwrap_or(PortState::Absent)
    }

    /// Set the physical identity of one of the four controller ports.
    /// Changing an accessory always de-energizes the old motor.
    pub fn set_port_state(&mut self, port: usize, state: PortState) {
        let slot = self
            .ports
            .get_mut(port)
            .unwrap_or_else(|| panic!("controller port {port} is outside physical ports 0..=3"));
        *slot = state;
        self.rumble_on[port] = false;
        self.rumble_unlocked[port] = false;
        self.accessory_links[port] = AccessoryLink::Wired;
    }

    pub fn accessory_link(&self, port: usize) -> AccessoryLink {
        self.accessory_links.get(port).copied().unwrap_or_default()
    }

    pub(crate) fn accessory(&self, port: usize) -> PortAccessory {
        PortAccessory {
            state: self.port_state(port),
            link: self.accessory_link(port),
            unlocked: self.rumble_unlocked[port],
            motor_on: self.rumble_on[port],
        }
    }

    /// Put one port at the point of a swap a save state recorded.
    pub(crate) fn restore_accessory(&mut self, port: usize, saved: PortAccessory) {
        if self.accessory(port) != saved {
            self.set_port_state(port, saved.state);
            self.accessory_links[port] = saved.link;
            self.rumble_unlocked[port] = saved.unlocked;
            self.rumble_on[port] = saved.motor_on;
        }
    }

    /// Pull the accessory out of a connected standard controller at `since`,
    /// to make room for `insert`. The motor stops and the controller itself
    /// stays connected.
    pub fn remove_accessory(&mut self, port: usize, insert: SwapAccessory, since: EmulatedInstant) {
        assert!(
            matches!(
                self.port_state(port),
                PortState::StandardControllerNoPak
                    | PortState::StandardControllerControllerPak
                    | PortState::StandardControllerRumblePak
            ),
            "controller port {port} holds {:?}, which has no swappable accessory",
            self.port_state(port)
        );
        self.set_port_state(port, PortState::StandardControllerNoPak);
        self.accessory_links[port] = AccessoryLink::Removed { insert, since };
    }

    /// Fill the slot [`Self::remove_accessory`] emptied. The accessory stays
    /// unusable until the game identifies the controller again, even if the
    /// game asked while the slot was empty.
    pub fn insert_accessory(&mut self, port: usize) {
        let AccessoryLink::Removed { insert, .. } = self.accessory_link(port) else {
            panic!("controller port {port} was not emptied before an insertion");
        };
        self.set_port_state(port, insert.port_state());
        self.accessory_links[port] = AccessoryLink::Unidentified;
    }

    /// Run one identify command: the reply, after which a changed accessory
    /// counts as seen. [`Self::query_response`] is the same reply without the
    /// side effect.
    pub fn identify(&mut self, port: usize) -> [u8; 3] {
        let response = self.query_response(port);
        if self.accessory_link(port) == AccessoryLink::Unidentified {
            self.accessory_links[port] = AccessoryLink::Identified { motor_ready: false };
        }
        response
    }

    /// Whether accessory reads and writes reach the inserted accessory. Until
    /// the game identifies a swapped one they fail like an empty slot.
    pub fn accessory_responds(&self, port: usize) -> bool {
        self.accessory_link(port) != AccessoryLink::Unidentified
    }

    /// `osMotorInit`: identify the accessory and ready a Rumble Pak, stopped.
    pub fn init_motor(&mut self, port: usize) -> Result<(), RumbleError> {
        self.identify(port);
        self.set_rumble(port, false)?;
        self.rumble_unlocked[port] = true;
        if let Some(AccessoryLink::Identified { motor_ready }) = self.accessory_links.get_mut(port)
        {
            *motor_ready = true;
        }
        Ok(())
    }

    /// Whether `osMotorStart`/`osMotorStop` reach the motor: always for a
    /// wired Rumble Pak, and only after `osMotorInit` for a swapped-in one.
    pub fn motor_ready(&self, port: usize) -> bool {
        !matches!(
            self.accessory_link(port),
            AccessoryLink::Unidentified | AccessoryLink::Identified { motor_ready: false }
        )
    }

    /// Start or stop the Rumble Pak attached to `port`.
    pub fn set_rumble(&mut self, port: usize, active: bool) -> Result<(), RumbleError> {
        match self.port_state(port) {
            PortState::StandardControllerRumblePak => {
                self.rumble_on[port] = active;
                Ok(())
            }
            PortState::StandardControllerControllerPak
            | PortState::StandardControllerTransferPak => Err(RumbleError::WrongDevice),
            PortState::VoiceRecognitionUnit => Err(RumbleError::WrongDevice),
            PortState::StandardControllerNoPak | PortState::Absent => Err(RumbleError::NoPak),
        }
    }

    pub fn rumble_unlocked(&self, port: usize) -> bool {
        self.rumble_unlocked[port]
    }

    pub(crate) fn set_rumble_unlocked(&mut self, port: usize, unlocked: bool) {
        self.rumble_unlocked[port] = unlocked;
    }

    pub fn rumble_active(&self, port: usize) -> bool {
        self.rumble_on.get(port).copied().unwrap_or(false)
    }

    /// Feed a controller's live button/stick state for `port` -- the host-
    /// facing half of the input seam. A subsequent `read_data_response(port)`
    /// (i.e. the game's next `osContGetReadData`) reflects it. An out-of-range
    /// port is ignored (there are only 4 physical ports); this never touches
    /// the port's present/absent identity, only what a present controller
    /// reports.
    pub fn set_input(&mut self, port: usize, input: ContInput) {
        if let Some(slot) = self.inputs.get_mut(port) {
            *slot = input;
        }
    }

    /// The current input state for `port` (idle default if never set / out of
    /// range) -- lets a harness read back what it fed.
    pub fn input(&self, port: usize) -> ContInput {
        self.inputs.get(port).copied().unwrap_or_default()
    }

    /// `osContStartQuery`/`__osSiRawStartDma`'s status-query response for
    /// `port`, without marking a swapped accessory as seen ([`Self::identify`]
    /// does that): the 3-byte PIF-format `[type_hi, type_lo, status]` a real
    /// 0xFF PIF command produces (public libultra manual). `Absent` reports
    /// `CONT_ABSENT` set and a zeroed type for host-side callers. These are
    /// not wire bytes: an empty port sends none, so the PIF walk sets the
    /// no-response bit in the RX length instead.
    pub fn query_response(&self, port: usize) -> [u8; 3] {
        match self.port_state(port) {
            PortState::StandardControllerNoPak => {
                let ty = CONT_TYPE_STANDARD;
                let status = match self.accessory_link(port) {
                    AccessoryLink::Removed { .. } => CONT_CARD_PULL,
                    _ => 0,
                };
                [(ty >> 8) as u8, (ty & 0xFF) as u8, status]
            }
            PortState::StandardControllerControllerPak
            | PortState::StandardControllerRumblePak
            | PortState::StandardControllerTransferPak => {
                let ty = CONT_TYPE_STANDARD;
                let status = match self.accessory_link(port) {
                    AccessoryLink::Unidentified => CONT_CARD_ON | CONT_CARD_PULL,
                    _ => CONT_CARD_ON,
                };
                [(ty >> 8) as u8, (ty & 0xFF) as u8, status]
            }
            // Public VRU Joybus captures identify the device as wire bytes
            // 00 01. `osContGetQuery` deliberately assembles those bytes in
            // the libultra order documented at its call site.
            PortState::VoiceRecognitionUnit => [0x00, 0x01, 0],
            PortState::Absent => [0, 0, CONT_ABSENT],
        }
    }

    /// `osContStartReadData`/`osContGetReadData`'s button/stick response for
    /// `port`: the documented 4-byte `[button_hi, button_lo, stick_x, stick_y]`
    /// PIF response shape, filled from the live input state a host harness fed
    /// via `set_input` (idle/all-neutral by default -- an honest un-driven
    /// controller, not a fabricated button-mash). `Absent` ports still return
    /// their (idle) input here; a caller must check `query_response`'s
    /// `CONT_ABSENT` bit / the pad's `errno` first, matching real libultra's
    /// own documented query-before-read usage pattern.
    pub fn read_data_response(&self, port: usize) -> [u8; 4] {
        self.input(port).read_data_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_zero_reports_standard_controller_no_pak() {
        let pif = PifModel::new();
        assert_eq!(pif.port_state(0), PortState::StandardControllerNoPak);
        let resp = pif.query_response(0);
        assert_eq!(resp, [0x05, 0x00, 0x00]);
        assert_eq!(resp[2] & CONT_CARD_ON, 0, "no pak present");
        assert_eq!(resp[2] & CONT_ABSENT, 0, "port 0 is populated");
    }

    #[test]
    fn ports_1_to_3_report_absent() {
        let pif = PifModel::new();
        for port in 1..4 {
            assert_eq!(pif.port_state(port), PortState::Absent);
            let resp = pif.query_response(port);
            assert_eq!(resp[2] & CONT_ABSENT, CONT_ABSENT);
        }
    }

    /// The property WM2000's four-player ready check
    /// (`func_801456C8`, `docs/rt64/RT64-WM2000-VERSUS-PLATEAU.md`) actually
    /// depends on: a port's presence is what decides the `errno` a game
    /// computes, and attaching a controller must flip it.
    ///
    /// libultra derives `OSContPad.errno` from the channel status as
    /// `(status & 0xC0) >> 4`, so `CONT_ABSENT`/`CHNL_ERR_NORESP` (`0x80`)
    /// yields `0x08` (`CONT_NO_RESPONSE_ERROR`) and a populated port yields
    /// `0`. WM2000's own linked libultra does exactly this at `0x8002F7CC`,
    /// and skips any port whose errno is nonzero -- which is why an empty
    /// port 1 makes a two-player match unstartable.
    #[test]
    fn attaching_a_controller_clears_the_no_response_errno() {
        // The errno a game computes from this port's channel status byte.
        fn guest_errno(pif: &PifModel, port: usize) -> u8 {
            (pif.query_response(port)[2] & 0xC0) >> 4
        }

        let mut pif = PifModel::new();
        // Default console: one controller, in port 0.
        assert_eq!(guest_errno(&pif, 0), 0, "port 0 is populated");
        for port in 1..4 {
            assert_eq!(
                guest_errno(&pif, port),
                0x08,
                "an empty port must report CONT_NO_RESPONSE_ERROR, port {port}"
            );
        }

        // Plugging a second controller in must make port 1 answer as present,
        // and must not disturb the ports left empty.
        pif.set_port_state(1, PortState::StandardControllerNoPak);
        assert_eq!(guest_errno(&pif, 1), 0, "an attached controller responds");
        assert_eq!(
            pif.query_response(1),
            [0x05, 0x00, 0x00],
            "an attached standard controller identifies as CONT_TYPE_STANDARD"
        );
        for port in 2..4 {
            assert_eq!(
                guest_errno(&pif, port),
                0x08,
                "attaching port 1 must not populate port {port}"
            );
        }

        // And it must be reversible: unplugging restores the no-response answer.
        pif.set_port_state(1, PortState::Absent);
        assert_eq!(guest_errno(&pif, 1), 0x08, "unplugged again");
    }

    #[test]
    fn idle_read_data_is_all_neutral() {
        let pif = PifModel::new();
        assert_eq!(pif.read_data_response(0), [0, 0, 0, 0]);
    }

    #[test]
    fn set_input_flows_into_read_data_response() {
        // The input seam: what a host harness feeds is what the read-data
        // response reports, in the `[button_hi, button_lo, stick_x, stick_y]`
        // PIF wire shape.
        let mut pif = PifModel::new();
        pif.set_input(
            0,
            ContInput {
                button: 0x1234,
                stick_x: -40,
                stick_y: 55,
            },
        );
        assert_eq!(
            pif.read_data_response(0),
            [0x12, 0x34, (-40i8) as u8, 55u8],
            "read-data must reflect the fed input, button high-byte first"
        );
        // Un-driven ports stay idle -- feeding port 0 doesn't bleed into 1.
        assert_eq!(pif.read_data_response(1), [0, 0, 0, 0]);
    }

    #[test]
    fn set_input_out_of_range_port_is_ignored_not_a_panic() {
        let mut pif = PifModel::new();
        pif.set_input(
            9,
            ContInput {
                button: 0xFFFF,
                stick_x: 1,
                stick_y: 1,
            },
        );
        // No panic, and no real port was disturbed.
        assert_eq!(pif.read_data_response(0), [0, 0, 0, 0]);
    }

    #[test]
    fn out_of_range_port_reports_absent_not_a_panic() {
        // 4 ports max on real hardware; a caller asking about port 7 is a
        // caller bug, but this is a pure query API with no rdram/DMA side
        // effect -- returning Absent (rather than panicking) matches "no
        // controller there" being a true statement for a nonexistent port,
        // not a silent success/no-op over guest-visible state.
        let pif = PifModel::new();
        assert_eq!(pif.port_state(7), PortState::Absent);
    }

    #[test]
    fn rumble_attachment_drives_query_and_motor_state() {
        let mut pif = PifModel::new();
        pif.set_port_state(0, PortState::StandardControllerRumblePak);
        assert_eq!(pif.query_response(0), [0x05, 0x00, CONT_CARD_ON]);
        assert_eq!(pif.set_rumble(0, true), Ok(()));
        assert!(pif.rumble_active(0));
        assert_eq!(pif.set_rumble(0, false), Ok(()));
        assert!(!pif.rumble_active(0));
    }

    #[test]
    fn rumble_access_distinguishes_no_pak_from_wrong_device() {
        let mut pif = PifModel::new();
        assert_eq!(pif.set_rumble(0, true), Err(RumbleError::NoPak));
        pif.set_port_state(0, PortState::StandardControllerControllerPak);
        assert_eq!(pif.set_rumble(0, true), Err(RumbleError::WrongDevice));
    }

    #[test]
    fn voice_unit_reports_public_wire_identifier() {
        let mut pif = PifModel::new();
        pif.set_port_state(0, PortState::VoiceRecognitionUnit);
        assert_eq!(pif.query_response(0), [0x00, 0x01, 0x00]);
    }
}
