//! What is in each controller port: for scheduled replay routes, and for a player's game.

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

/// Apply changed controller port presence bits to `set_port`, capped to
/// `port_count.clamp(1, 4)`. Only ports whose presence bit changed are updated
/// so hot-plugging P2–P4 never clears an active Rumble Pak motor on another
/// port (since `PifModel::set_port_state` de-energizes the modified port).
pub fn sync_pif_ports(
    prev_applied_mask: u8,
    desired_mask: u8,
    port_count: usize,
    mut set_port: impl FnMut(usize, fn64_runtime::PortState),
) -> u8 {
    let cap = port_count.clamp(1, 4);
    let cap_bits = ((1u8 << cap) - 1) & 0x0F;
    let effective = (desired_mask | 0x01) & cap_bits;
    if effective == prev_applied_mask {
        return prev_applied_mask;
    }
    for port in 0..4 {
        let bit = 1u8 << port;
        let was_present = (prev_applied_mask & bit) != 0;
        let now_present = (effective & bit) != 0;
        if was_present != now_present {
            let state = if now_present {
                fn64_runtime::PortState::StandardControllerRumblePak
            } else {
                fn64_runtime::PortState::Absent
            };
            set_port(port, state);
        }
    }
    effective
}
