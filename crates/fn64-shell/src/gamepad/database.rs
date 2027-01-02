//! Controller hardware family detection (USB VID/PID, SDL GUID/UUID, and
//! neutral device-name fallback) plus structural reachability verification
//! against `SDL_GameControllerDB` as shipped by `gilrs` 0.11.2.
//! An entry says what can be routed, not which controls the OS actually exposes.

use fn64_ui::couch::InputGlyphSet;

/// Standard USB HID vendor IDs used for physical button-layout classification.
pub const VID_STANDARD_ABXY: u16 = 0x045E; // standard ABXY pad
pub const VID_SHAPE_BUTTONS: u16 = 0x054C; // shape-button pad
pub const VID_CLASSIC_AND_INVERTED_ABXY: u16 = 0x057E; // 6-button classic & inverted-ABXY pads
pub const VID_PC_ABXY_ALT: u16 = 0x28DE; // PC standard ABXY controller
pub const VID_PC_DUAL_MODE: u16 = 0x046D; // PC dual-mode XInput ABXY pad

/// Standard USB HID product IDs under [`VID_CLASSIC_AND_INVERTED_ABXY`].
pub const PID_CLASSIC_SIX_BUTTON: u16 = 0x2019; // 6-button classic USB/BT pad
pub const PID_DUAL_STICK_INVERTED_PRO: u16 = 0x2009; // dual-stick inverted-ABXY pro pad
pub const PID_INVERTED_SPLIT_LEFT: u16 = 0x2006; // split inverted-ABXY pad (left)
pub const PID_INVERTED_SPLIT_RIGHT: u16 = 0x2007; // split inverted-ABXY pad (right)
pub const PID_INVERTED_GRIP: u16 = 0x200E; // combined grip inverted-ABXY pad

/// Physical hardware controller family used for dynamic UI glyphs and layout
/// presets (strictly trademark-free neutral hardware layout categories).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ControllerFamily {
    /// Four-button diamond with South=A, East=B, LB/RB shoulders, Menu/View.
    StandardAbxy,
    /// Four-button geometric shape layout (Cross/Circle/Square/Triangle, L1/R1, Options).
    ShapeButtons,
    /// Six-button classic N64-style layout (A/B, C-cluster, L/R/Z, ZR, Start).
    ClassicSixButton,
    /// Dual-stick controller with inverted East/South ABXY face labels.
    DualStickInvertedAbxy,
    /// Unrecognized generic HID gamepad.
    #[default]
    Generic,
}

impl ControllerFamily {
    pub const fn label(self) -> &'static str {
        match self {
            Self::StandardAbxy => "Standard ABXY Controller",
            Self::ShapeButtons => "Shape-Button Controller",
            Self::ClassicSixButton => "Classic 6-Button Controller",
            Self::DualStickInvertedAbxy => "Dual-Stick Inverted-ABXY Controller",
            Self::Generic => "Generic Gamepad",
        }
    }

    /// Map this detected hardware family to the single active UI [`InputGlyphSet`].
    pub const fn glyph_set(self) -> InputGlyphSet {
        match self {
            Self::ClassicSixButton => InputGlyphSet::ClassicSixButton,
            Self::ShapeButtons => InputGlyphSet::ShapeButtons,
            Self::StandardAbxy | Self::DualStickInvertedAbxy | Self::Generic => {
                InputGlyphSet::StandardAbxy
            }
        }
    }

    /// Map this detected hardware family into the shared UI [`fn64_ui::couch::ControllerFamily`].
    pub const fn to_ui(self) -> fn64_ui::couch::ControllerFamily {
        match self {
            Self::StandardAbxy => fn64_ui::couch::ControllerFamily::StandardAbxy,
            Self::ShapeButtons => fn64_ui::couch::ControllerFamily::ShapeButtons,
            Self::ClassicSixButton => fn64_ui::couch::ControllerFamily::ClassicSixButton,
            Self::DualStickInvertedAbxy => fn64_ui::couch::ControllerFamily::InvertedAbxy,
            Self::Generic => fn64_ui::couch::ControllerFamily::Generic,
        }
    }
}

/// Extract little-endian `(vendor_id, product_id)` from a 16-byte SDL2/gilrs
/// controller UUID (bytes `4..6` = VID, bytes `8..10` = PID).
pub const fn uuid_vid_pid(uuid: [u8; 16]) -> Option<(u16, u16)> {
    let vid = u16::from_le_bytes([uuid[4], uuid[5]]);
    let pid = u16::from_le_bytes([uuid[8], uuid[9]]);
    if vid == 0 && pid == 0 {
        None
    } else {
        Some((vid, pid))
    }
}

/// Parse little-endian `(vendor_id, product_id)` from a 32-hex-character
/// `SDL_GameControllerDB` GUID string.
pub fn parse_sdl_guid_vid_pid(guid: &str) -> Option<(u16, u16)> {
    let bytes = guid.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let hex_byte = |offset: usize| -> Option<u8> {
        let s = std::str::from_utf8(bytes.get(offset..offset + 2)?).ok()?;
        u8::from_str_radix(s, 16).ok()
    };
    let vid = u16::from_le_bytes([hex_byte(8)?, hex_byte(10)?]);
    let pid = u16::from_le_bytes([hex_byte(16)?, hex_byte(18)?]);
    if vid == 0 && pid == 0 {
        None
    } else {
        Some((vid, pid))
    }
}

/// Classify a controller from its USB HID `(vendor_id, product_id)`.
pub const fn classify_vid_pid(vendor_id: u16, product_id: u16) -> Option<ControllerFamily> {
    match (vendor_id, product_id) {
        // 6-button classic USB/BT pad
        (VID_CLASSIC_AND_INVERTED_ABXY, PID_CLASSIC_SIX_BUTTON) => {
            Some(ControllerFamily::ClassicSixButton)
        }
        // Dual-stick inverted-ABXY pro & split controllers
        (
            VID_CLASSIC_AND_INVERTED_ABXY,
            PID_DUAL_STICK_INVERTED_PRO
            | PID_INVERTED_SPLIT_LEFT
            | PID_INVERTED_SPLIT_RIGHT
            | PID_INVERTED_GRIP,
        ) => Some(ControllerFamily::DualStickInvertedAbxy),
        // Classic 6-button USB adapters & third-party N64 controllers (from stock DB)
        (0x289B, 0x0032 | 0x003C | 0x0060 | 0x0061 | 0x0063 | 0x0064)
        | (0x06F7, 0x0001)
        | (0x1234, 0x0004)
        | (0x2F24, 0x00F4 | 0x00F5)
        | (0x2E24, 0x200B | 0x0BFF)
        | (0x0079, 0x1879 | 0x954E)
        | (0x2DC8, 0x9002 | 0x3830 | 0x2869 | 0x3019)
        | (0x0925, 0x1700)
        | (0x1740, 0x057F) => Some(ControllerFamily::ClassicSixButton),
        // Shape-button dual-stick pads
        (VID_SHAPE_BUTTONS, _) => Some(ControllerFamily::ShapeButtons),
        // Standard ABXY dual-stick pads
        (VID_STANDARD_ABXY, _)
        | (VID_PC_ABXY_ALT, _)
        | (VID_PC_DUAL_MODE, 0xC21D | 0xC21F) => Some(ControllerFamily::StandardAbxy),
        _ => None,
    }
}

/// Vendor-only fallback when the host exposes a vendor ID without a product ID.
pub const fn classify_vendor(vendor_id: u16) -> Option<ControllerFamily> {
    match vendor_id {
        VID_SHAPE_BUTTONS => Some(ControllerFamily::ShapeButtons),
        VID_STANDARD_ABXY | VID_PC_ABXY_ALT => Some(ControllerFamily::StandardAbxy),
        _ => None,
    }
}

/// Neutral token fallback when OS HID drivers omit USB VID/PID.
///
/// Relies strictly on generic protocol/layout keywords without third-party
/// console or hardware trademarks; primary classification uses numeric USB
/// VID/PID and SDL GUID/UUID bytes.
pub fn classify_name(name: &str) -> Option<ControllerFamily> {
    let lower = name.to_ascii_lowercase();
    let has_token = |needle: &str| {
        lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == needle)
    };
    if has_token("n64") {
        return Some(ControllerFamily::ClassicSixButton);
    }
    if lower.contains("xinput") {
        return Some(ControllerFamily::StandardAbxy);
    }
    None
}

/// Classify a connected controller from its VID/PID, gilrs UUID, OS device
/// name, and SDL mapping name, preferring explicit hardware IDs over names.
pub fn classify_controller(
    vendor_id: Option<u16>,
    product_id: Option<u16>,
    uuid: Option<[u8; 16]>,
    name: Option<&str>,
    map_name: Option<&str>,
) -> ControllerFamily {
    if let (Some(vid), Some(pid)) = (vendor_id, product_id) {
        if let Some(family) = classify_vid_pid(vid, pid) {
            return family;
        }
    }
    if let Some((vid, pid)) = uuid.and_then(uuid_vid_pid) {
        if let Some(family) = classify_vid_pid(vid, pid) {
            return family;
        }
    }
    if let Some(vid) = vendor_id.or_else(|| uuid.and_then(uuid_vid_pid).map(|(v, _)| v)) {
        if let Some(family) = classify_vendor(vid) {
            return family;
        }
    }
    if let Some(family) = name.and_then(classify_name) {
        return family;
    }
    if let Some(family) = map_name.and_then(classify_name) {
        return family;
    }
    ControllerFamily::Generic
}

/// Detect the connected hardware family for a 0-based controller port (`0..4`).
/// Returns `None` when no physical gamepad is connected to that port.
pub fn detect_port_family(gamepads: &super::Gamepads, port: usize) -> Option<ControllerFamily> {
    let pad = if port == 0 {
        gamepads.p1_pad()?
    } else {
        gamepads.pad_for_port(port)?
    };
    Some(classify_controller(
        pad.vendor_id(),
        pad.product_id(),
        Some(pad.uuid()),
        Some(pad.name()),
        pad.map_name(),
    ))
}

/// Detect the connected hardware family for Port 1 (`None` when keyboard-only).
pub fn detect_p1_family(gamepads: &super::Gamepads) -> Option<ControllerFamily> {
    detect_port_family(gamepads, 0)
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::ControllerFamily;
    use super::*;
    use crate::input_map::*;

    #[test]
    fn classifies_all_hardware_families_by_vid_pid_and_uuid() {
        // 6-button classic USB/BT pad (057E:2019)
        assert_eq!(
            classify_vid_pid(0x057E, 0x2019),
            Some(ControllerFamily::ClassicSixButton)
        );
        assert_eq!(
            ControllerFamily::ClassicSixButton.glyph_set(),
            InputGlyphSet::ClassicSixButton
        );

        // Standard ABXY pads (045E:*)
        for pid in [0x028E, 0x02D1, 0x02EA, 0x02FD, 0x0B12, 0x0B13, 0x0B20] {
            assert_eq!(
                classify_vid_pid(0x045E, pid),
                Some(ControllerFamily::StandardAbxy),
                "045E:{pid:04x}"
            );
        }

        // Shape-button pads (054C:*)
        for pid in [0x05C4, 0x09CC, 0x0BA0, 0x0CE6, 0x0DF2] {
            assert_eq!(
                classify_vid_pid(0x054C, pid),
                Some(ControllerFamily::ShapeButtons),
                "054C:{pid:04x}"
            );
        }
        assert_eq!(
            ControllerFamily::ShapeButtons.glyph_set(),
            InputGlyphSet::ShapeButtons
        );

        // Dual-stick inverted-ABXY pro & split controllers (057E:2009 etc.)
        for pid in [0x2009, 0x2006, 0x2007, 0x200E] {
            assert_eq!(
                classify_vid_pid(0x057E, pid),
                Some(ControllerFamily::DualStickInvertedAbxy),
                "057E:{pid:04x}"
            );
        }
        assert_eq!(
            ControllerFamily::DualStickInvertedAbxy.glyph_set(),
            InputGlyphSet::StandardAbxy
        );

        // Unknown hardware falls back cleanly to Generic.
        assert_eq!(
            classify_controller(Some(0x1234), Some(0x9999), None, Some("USB Pad"), None),
            ControllerFamily::Generic
        );
        assert_eq!(
            ControllerFamily::Generic.glyph_set(),
            InputGlyphSet::StandardAbxy
        );
    }

    #[test]
    fn parses_sdl_guids_and_uuid_bytes_accurately() {
        // 03000000 7e05 0000 1920 0000 01000000 -> VID 0x057E, PID 0x2019
        assert_eq!(
            parse_sdl_guid_vid_pid("030000007e0500001920000001000000"),
            Some((0x057E, 0x2019))
        );
        // 03000000 4c05 0000 e60c 0000 00010000 -> VID 0x054C, PID 0x0CE6
        assert_eq!(
            parse_sdl_guid_vid_pid("030000004c050000e60c000000010000"),
            Some((0x054C, 0x0CE6))
        );
        // 03000000 5e04 0000 130b 0000 11050000 -> VID 0x045E, PID 0x0B13
        assert_eq!(
            parse_sdl_guid_vid_pid("030000005e040000130b000011050000"),
            Some((0x045E, 0x0B13))
        );
        // 03000000 7e05 0000 0920 0000 00000000 -> VID 0x057E, PID 0x2009
        assert_eq!(
            parse_sdl_guid_vid_pid("030000007e0500000920000000000000"),
            Some((0x057E, 0x2009))
        );

        let uuid = [
            0x03, 0x00, 0x00, 0x00, 0x7E, 0x05, 0x00, 0x00, 0x19, 0x20, 0x00, 0x00, 0x01, 0x00,
            0x00, 0x00,
        ];
        assert_eq!(uuid_vid_pid(uuid), Some((0x057E, 0x2019)));
        assert_eq!(
            classify_controller(None, None, Some(uuid), None, None),
            ControllerFamily::ClassicSixButton
        );
        assert_eq!(uuid_vid_pid([0u8; 16]), None);
    }

    #[test]
    fn name_fallback_handles_driver_omitted_vid_pid_without_false_positives() {
        assert_eq!(
            classify_controller(None, None, None, Some("Wireless N64 Pad"), None),
            ControllerFamily::ClassicSixButton
        );
        assert_eq!(
            classify_controller(None, None, None, Some("XInput Gamepad"), None),
            ControllerFamily::StandardAbxy
        );
        // Hardware families without explicit VID/PID fall back cleanly to Generic.
        assert_eq!(
            classify_controller(None, None, None, Some("Bluetooth Pad"), None),
            ControllerFamily::Generic
        );
        // Partial substring "n64" inside another word does not misclassify.
        assert_eq!(
            classify_controller(None, None, None, Some("USB Gamepad XN640"), None),
            ControllerFamily::Generic
        );
    }

    #[test]
    fn stock_database_entries_classify_cleanly_by_guid() {
        let mut counts = [0usize; 5];
        for line in include_str!("controllerdb.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
        {
            let mut columns = line.split(',');
            let guid = columns.next().unwrap();
            let name = columns.next().unwrap();
            let (vid, pid) = parse_sdl_guid_vid_pid(guid).expect("valid SDL GUID");
            let family = classify_controller(Some(vid), Some(pid), None, Some(name), Some(name));
            let bucket = match family {
                ControllerFamily::ClassicSixButton => 0,
                ControllerFamily::StandardAbxy => 1,
                ControllerFamily::ShapeButtons => 2,
                ControllerFamily::DualStickInvertedAbxy => 3,
                ControllerFamily::Generic => 4,
            };
            counts[bucket] += 1;
        }
        // Every single entry in the 80-row excerpt maps to a concrete family (0 Generic).
        assert!(counts[0] > 0, "expected ClassicSixButton entries");
        assert!(counts[1] > 0, "expected StandardAbxy entries");
        assert!(counts[2] > 0, "expected ShapeButtons entries");
        assert!(counts[3] > 0, "expected DualStickInvertedAbxy entries");
        assert_eq!(counts[4], 0, "every stock DB entry should classify concretely");
    }

    #[test]
    fn stock_database_reachability() {
        let bindings = InputConfig::default().gamepad;
        let mut count = 0;
        let mut half_axes = 0;
        for line in include_str!("controllerdb.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
        {
            let mut columns = line.split(',');
            let id = columns.next().unwrap();
            let name = columns.next().unwrap();
            let fields: std::collections::BTreeMap<_, _> =
                columns.filter_map(|s| s.split_once(':')).collect();
            let has = |key: &str| fields.contains_key(key);
            let controls = [
                ("a", Button::South),
                ("b", Button::East),
                ("x", Button::West),
                ("y", Button::North),
                ("leftstick", Button::LeftThumb),
                ("rightstick", Button::RightThumb),
                ("start", Button::Start),
                ("lefttrigger", Button::LeftTrigger2),
                ("leftshoulder", Button::LeftTrigger),
                ("rightshoulder", Button::RightTrigger),
                ("dpup", Button::DPadUp),
                ("dpdown", Button::DPadDown),
                ("dpleft", Button::DPadLeft),
                ("dpright", Button::DPadRight),
            ];
            let layout = Layout::detect(Some(name), |b| {
                controls.iter().any(|(k, host)| *host == b && has(k))
            });
            let mut reached = 0;
            for (key, button) in controls {
                if has(key) {
                    let result = mapped_buttons(layout, &bindings, |b| b == button);
                    if key == "b" {
                        assert_eq!(result, if has("x") { 0 } else { BTN_B }, "{name} {id}");
                    }
                    reached |= result;
                }
            }
            assert!(has("leftx") && has("lefty"), "{name} {id}");
            if has("rightx") && has("righty") {
                for (x, y, expected) in [
                    (1., 0., BTN_CRIGHT),
                    (-1., 0., BTN_CLEFT),
                    (0., 1., BTN_CUP),
                    (0., -1., BTN_CDOWN),
                ] {
                    assert_eq!(stick_buttons(x, y), expected);
                    reached |= stick_buttons(x, y);
                }
            } else {
                assert!(
                    ["+rightx", "-rightx", "+righty", "-righty"]
                        .into_iter()
                        .all(|k| fields[k].starts_with('b')),
                    "{name} {id}"
                );
                half_axes += 1;
            }
            let missing: Vec<_> = N64Button::ALL
                .into_iter()
                .filter(|b| reached & b.bit() == 0)
                .collect();
            if !missing.is_empty() {
                println!("{name} {} {id} missing {missing:?}", fields["platform"]);
            }
            let mut expected = if has("rightx") {
                0
            } else {
                BTN_CUP | BTN_CDOWN | BTN_CLEFT | BTN_CRIGHT
            };
            match (name, fields["platform"]) {
                ("Mayflash N64 Adapter", "Windows") if id == "03000000790000007918000000000000" => {
                    expected |= BTN_R
                }
                ("Hyperkin Admiral N64 Controller", "Android") => {
                    expected |= BTN_DUP | BTN_DDOWN | BTN_DLEFT | BTN_DRIGHT
                }
                ("Raphnet GC and N64 Adapter", _) if !has("leftshoulder") => expected |= BTN_L,
                _ => {}
            }
            assert_eq!(
                missing.iter().fold(0, |bits, b| bits | b.bit()),
                expected,
                "{name} {id}"
            );
            count += 1;
        }
        assert_eq!((count, half_axes), (80, 28));
    }
}
