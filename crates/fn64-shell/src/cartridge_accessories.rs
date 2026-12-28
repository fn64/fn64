//! Which controller accessories a cartridge uses, and the one a player's game
//! starts with. The table is data taken from ares; see its header.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
use sha2::{Digest, Sha256};

#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
const TABLE: &str = include_str!("../data/cartridge-accessories.txt");

/// Restart-safe accessory configuration for controller port 1.
///
/// Transfer Pak hot-swapping is intentionally not exposed here (deferred to M7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PortOneAccessory {
    RumblePak,
    ControllerPak,
    None,
}

impl PortOneAccessory {
    pub const fn as_toml_str(self) -> &'static str {
        match self {
            Self::RumblePak => "rumble-pak",
            Self::ControllerPak => "controller-pak",
            Self::None => "none",
        }
    }

    pub fn parse_toml_str(raw: &str) -> Option<Self> {
        match raw.trim() {
            "rumble-pak" => Some(Self::RumblePak),
            "controller-pak" => Some(Self::ControllerPak),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::RumblePak => "Rumble Pak",
            Self::ControllerPak => "Controller Pak",
            Self::None => "None",
        }
    }

    pub const fn encode(self) -> u8 {
        match self {
            Self::RumblePak => 0,
            Self::ControllerPak => 1,
            Self::None => 2,
        }
    }

    pub const fn decode(code: u8) -> Self {
        match code {
            1 => Self::ControllerPak,
            2 => Self::None,
            _ => Self::RumblePak,
        }
    }
}

/// Optional `p1-accessory` in `[game."<sha256>".settings]` selecting Rumble Pak,
/// Controller Pak, or None for port 1 on boot (restart-safe). Consumed before
/// declarative title settings validation.
pub fn take_p1_accessory(settings: &mut BTreeMap<String, toml::Value>) -> Option<PortOneAccessory> {
    settings.remove("p1-accessory").map(|value| {
        value
            .as_str()
            .and_then(PortOneAccessory::parse_toml_str)
            .unwrap_or_else(|| {
                panic!(
                    "fn64: p1-accessory must be \"rumble-pak\", \"controller-pak\", or \"none\", got {value}"
                )
            })
    })
}

/// Resolve the active port 1 accessory from an optional explicit `p1-accessory`
/// setting and the effective `controller-pak` boolean setting.
pub const fn resolve_p1_accessory(
    explicit: Option<PortOneAccessory>,
    controller_pak_enabled: bool,
) -> PortOneAccessory {
    if controller_pak_enabled {
        PortOneAccessory::ControllerPak
    } else if matches!(explicit, Some(PortOneAccessory::None)) {
        PortOneAccessory::None
    } else {
        PortOneAccessory::RumblePak
    }
}

/// Persist a restart-safe port 1 accessory choice into `fn64.toml` under
/// `[game.<rom_sha256>.settings]`, keeping `p1-accessory` and `controller-pak`
/// synchronized for netplay admission and legacy settings consumers.
pub fn save_p1_accessory(
    config_dir: Option<&Path>,
    rom_sha256: &str,
    accessory: PortOneAccessory,
) -> io::Result<()> {
    crate::video_config::save_title_setting(
        config_dir,
        rom_sha256,
        "p1-accessory",
        &fn64_ui::SettingValue::Enum(accessory.as_toml_str().to_owned()),
    )?;
    crate::video_config::save_title_setting(
        config_dir,
        rom_sha256,
        "controller-pak",
        &fn64_ui::SettingValue::Bool(accessory == PortOneAccessory::ControllerPak),
    )
}

#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accessories {
    pub controller_pak: bool,
    pub rumble_pak: bool,
}

/// The accessory in port 1 when nobody has chosen one.
#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartingAccessory {
    ControllerPak,
    RumblePak,
}

#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
impl StartingAccessory {
    /// Prefer storage when the game can use either pak.
    pub fn for_cartridge(accessories: Option<Accessories>) -> Self {
        match accessories {
            Some(Accessories {
                controller_pak: true,
                ..
            }) => Self::ControllerPak,
            _ => Self::RumblePak,
        }
    }
}

/// Whether this launch gives port 1 a Controller Pak nobody asked for. A saved
/// `controller-pak` choice always wins, either way.
#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
pub fn starts_with_controller_pak(
    knobs: &crate::cli::Knobs,
    saved_settings: &BTreeMap<String, toml::Value>,
    rom: &[u8],
) -> bool {
    knobs.is_players_own_game()
        && !saved_settings.contains_key("controller-pak")
        && StartingAccessory::for_cartridge(for_rom(rom)) == StartingAccessory::ControllerPak
}

/// A ROM header's cartridge code, region and revision.
#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
#[derive(Clone, Copy)]
struct Cartridge {
    code: [u8; 3],
    region: u8,
    revision: u8,
}

#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
impl Cartridge {
    fn read(rom: &[u8]) -> Option<Self> {
        let &[a, b, c, region, revision] = rom.get(0x3B..0x40)? else {
            unreachable!("five header bytes")
        };
        Some(Self {
            code: [a, b, c],
            region,
            revision,
        })
    }

    fn key(&self) -> String {
        Sha256::digest(self.code)[..6]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// Look up a ROM image in native (z64) byte order. `None` is a cartridge the
/// table does not list.
#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
pub fn for_rom(rom: &[u8]) -> Option<Accessories> {
    look_up(TABLE, &Cartridge::read(rom)?)
}

#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
fn look_up(table: &str, cartridge: &Cartridge) -> Option<Accessories> {
    let key = cartridge.key();
    let mut best: Option<(usize, Accessories)> = None;
    for (row_key, region, revision, accessories) in rows(table) {
        let matches = row_key == key
            && region.is_none_or(|region| region == cartridge.region)
            && revision.is_none_or(|revision| revision == cartridge.revision);
        let specific = usize::from(region.is_some()) + usize::from(revision.is_some());
        if matches && best.is_none_or(|(other, _)| other < specific) {
            best = Some((specific, accessories));
        }
    }
    best.map(|(_, accessories)| accessories)
}

#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
fn rows(table: &str) -> impl Iterator<Item = (&str, Option<u8>, Option<u8>, Accessories)> {
    table
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| {
            parse_row(line).unwrap_or_else(|| panic!("bad cartridge accessory row {line:?}"))
        })
}

#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
fn parse_row(line: &str) -> Option<(&str, Option<u8>, Option<u8>, Accessories)> {
    let mut fields = line.split(' ');
    let key = fields.next()?;
    let region = match fields.next()?.as_bytes() {
        [b'*'] => None,
        [region] => Some(*region),
        _ => return None,
    };
    let revision = match fields.next()? {
        "*" => None,
        revision => Some(revision.parse().ok()?),
    };
    let (controller_pak, rumble_pak) = match fields.next()? {
        "CR" => (true, true),
        "C" => (true, false),
        "R" => (false, true),
        "-" => (false, false),
        _ => return None,
    };
    let accessories = Accessories {
        controller_pak,
        rumble_pak,
    };
    fields
        .next()
        .is_none()
        .then_some((key, region, revision, accessories))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn rom(code: &[u8; 3], region: u8, revision: u8) -> Vec<u8> {
        let mut rom = vec![0; 0x40];
        rom[0x3B..0x3E].copy_from_slice(code);
        rom[0x3E..].copy_from_slice(&[region, revision]);
        rom
    }

    fn uses(controller_pak: bool, rumble_pak: bool) -> Option<Accessories> {
        Some(Accessories {
            controller_pak,
            rumble_pak,
        })
    }

    #[test]
    fn the_most_specific_row_wins_in_any_order() {
        let key = Cartridge::read(&rom(b"zz1", 0, 0)).unwrap().key();
        let mut lines = [
            format!("{key} * * C"),
            format!("{key} Q * R"),
            format!("{key} Q 2 CR"),
        ];
        for _ in 0..2 {
            let table = lines.join("\n");
            let at = |region, revision| {
                look_up(
                    &table,
                    &Cartridge::read(&rom(b"zz1", region, revision)).unwrap(),
                )
            };
            assert_eq!(at(b'P', 2), uses(true, false));
            assert_eq!(at(b'Q', 0), uses(false, true));
            assert_eq!(at(b'Q', 2), uses(true, true));
            let other = Cartridge::read(&rom(b"zz2", b'Q', 2)).unwrap();
            assert_eq!(look_up(&table, &other), None);
            lines.reverse();
        }
    }

    #[test]
    fn a_short_rom_or_unknown_code_is_unlisted() {
        assert_eq!(for_rom(&[0; 0x3F]), None);
        assert_eq!(for_rom(&rom(&[0; 3], 0, 0)), None);
    }

    #[test]
    fn controller_pak_takes_priority_whenever_supported() {
        let start = StartingAccessory::for_cartridge;
        assert_eq!(start(uses(true, false)), StartingAccessory::ControllerPak);
        assert_eq!(start(uses(true, true)), StartingAccessory::ControllerPak);
        for other in [uses(false, true), uses(false, false), None] {
            assert_eq!(start(other), StartingAccessory::RumblePak);
        }
    }

    /// A ROM of some listed cartridge with these accessories. The search keeps
    /// real cartridge codes out of this file.
    fn listed_rom(accessories: Option<Accessories>) -> Vec<u8> {
        let symbols = || (b'0'..=b'9').chain(b'A'..=b'Z');
        symbols()
            .flat_map(|a| symbols().flat_map(move |b| symbols().map(move |c| [a, b, c])))
            .map(|code| rom(&code, 0, 0))
            .find(|rom| for_rom(rom) == accessories)
            .expect("a listed cartridge")
    }

    #[test]
    fn only_player_launches_without_a_saved_choice_apply_the_controller_pak_default() {
        let players = crate::cli::Knobs {
            players_game: true,
            ..Default::default()
        };
        let nothing_saved = BTreeMap::new();
        let scripted = crate::cli::Knobs::default();
        for accessories in [uses(true, false), uses(true, true)] {
            let rom = listed_rom(accessories);
            assert!(starts_with_controller_pak(&players, &nothing_saved, &rom));
            assert!(!starts_with_controller_pak(&scripted, &nothing_saved, &rom));
            for choice in [false, true] {
                let saved = BTreeMap::from([("controller-pak".to_owned(), choice.into())]);
                assert!(!starts_with_controller_pak(&players, &saved, &rom));
            }
        }
    }

    #[test]
    fn the_table_has_one_row_per_case_and_a_general_row_for_every_key() {
        let mut cases = BTreeSet::new();
        let mut keys = BTreeSet::new();
        for (key, region, revision, _) in rows(TABLE) {
            assert!(
                key.len() == 12
                    && key
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
                "{key}"
            );
            assert!(region.is_some() || revision.is_none(), "{key}");
            assert!(cases.insert((key, region, revision)), "{key} twice");
            keys.insert(key);
        }
        assert_eq!(keys.len(), 402);
        assert!(keys.iter().all(|key| cases.contains(&(*key, None, None))));
    }

    /// The corpus tools must keep attaching a pak only when told to.
    #[test]
    fn no_tool_depends_on_the_app() {
        let tools = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools");
        let mut seen = 0;
        for entry in std::fs::read_dir(tools).unwrap() {
            let manifest = entry.unwrap().path().join("Cargo.toml");
            let Ok(text) = std::fs::read_to_string(&manifest) else {
                continue;
            };
            seen += 1;
            assert!(!text.contains("fn64-shell"), "{}", manifest.display());
        }
        assert!(seen >= 3, "only {seen} tool manifests");
    }

    #[test]
    fn f10_p1_accessory_selection_roundtrips_and_keeps_controller_pak_flag_synced() {
        let dir = tempfile::tempdir().unwrap();
        let sha = "2".repeat(64);

        for accessory in [
            PortOneAccessory::ControllerPak,
            PortOneAccessory::None,
            PortOneAccessory::RumblePak,
        ] {
            save_p1_accessory(Some(dir.path()), &sha, accessory).unwrap();
            let text = std::fs::read_to_string(dir.path().join("fn64.toml")).unwrap();
            let root: toml::Table = toml::from_str(&text).unwrap();
            let settings_table = root["game"][&sha]["settings"].as_table().unwrap();
            let mut raw: BTreeMap<String, toml::Value> = settings_table
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();

            let explicit = take_p1_accessory(&mut raw);
            assert_eq!(explicit, Some(accessory));
            let cpak = raw
                .get("controller-pak")
                .and_then(toml::Value::as_bool)
                .unwrap();
            assert_eq!(cpak, accessory == PortOneAccessory::ControllerPak);
            assert_eq!(resolve_p1_accessory(explicit, cpak), accessory);
        }

        // Legacy configs with only `controller-pak` resolve cleanly.
        assert_eq!(
            resolve_p1_accessory(None, true),
            PortOneAccessory::ControllerPak
        );
        assert_eq!(
            resolve_p1_accessory(None, false),
            PortOneAccessory::RumblePak
        );
        assert_eq!(
            PortOneAccessory::decode(PortOneAccessory::None.encode()),
            PortOneAccessory::None
        );
    }
}
