//! Controller-port attachment for scheduled replay routes.

/// Physically populate every port the route drives, and leave the rest as the
/// `PifModel` default has them.
///
/// This is the missing half of the input seam. `set_controller_state` feeds a
/// port's button/stick bytes, but a port whose `PortState` is `Absent` answers
/// `osContStartQuery` with `CONT_ABSENT` -- so libultra's Controller Manager
/// records it as unconnected in `osContGetQuery`'s bitpattern and the game
/// never issues read-data for it. Feeding inputs to an absent port is
/// therefore inert: the bytes are stored and nothing reads them.
///
/// Port 0 stays populated unconditionally, matching the `PifModel` default, so
/// a route that drives nothing still boots as a single-player session and the
/// committed single-player routes are unaffected.
pub fn attach_controllers_for_driven_ports(driven: [bool; 4]) {
    for (port, driven) in driven.into_iter().enumerate() {
        if driven && port != 0 {
            fn64_abi::set_controller_port_state(
                port,
                fn64_runtime::PortState::StandardControllerNoPak,
            );
        }
    }
}
