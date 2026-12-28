//! Controller hardware family detection and structural reachability from
//! `SDL_GameControllerDB` as shipped by `gilrs` 0.11.2.
//! An entry says what can be routed, not which controls the OS actually exposes.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::input_map::*;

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
