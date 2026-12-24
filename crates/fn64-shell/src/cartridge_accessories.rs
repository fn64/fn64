//! Which controller accessories a cartridge uses, and the one a player's game
//! starts with. The table is data taken from ares; see its header.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

const TABLE: &str = include_str!("../data/cartridge-accessories.txt");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accessories {
    pub controller_pak: bool,
    pub rumble_pak: bool,
}

/// The accessory in port 1 when nobody has chosen one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartingAccessory {
    ControllerPak,
    RumblePak,
}

impl StartingAccessory {
    /// A game that uses both starts with the Rumble Pak: until a player can
    /// swap paks during play, a Controller Pak would take its rumble away.
    pub fn for_cartridge(accessories: Option<Accessories>) -> Self {
        match accessories {
            Some(Accessories {
                controller_pak: true,
                rumble_pak: false,
            }) => Self::ControllerPak,
            _ => Self::RumblePak,
        }
    }
}

/// Whether this launch gives port 1 a Controller Pak nobody asked for. A saved
/// `controller-pak` choice always wins, either way.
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
#[derive(Clone, Copy)]
struct Cartridge {
    code: [u8; 3],
    region: u8,
    revision: u8,
}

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
pub fn for_rom(rom: &[u8]) -> Option<Accessories> {
    look_up(TABLE, &Cartridge::read(rom)?)
}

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

fn rows(table: &str) -> impl Iterator<Item = (&str, Option<u8>, Option<u8>, Accessories)> {
    table
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| {
            parse_row(line).unwrap_or_else(|| panic!("bad cartridge accessory row {line:?}"))
        })
}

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
    fn only_a_game_that_needs_no_rumble_starts_with_the_controller_pak() {
        let start = StartingAccessory::for_cartridge;
        assert_eq!(start(uses(true, false)), StartingAccessory::ControllerPak);
        for other in [
            uses(true, true),
            uses(false, true),
            uses(false, false),
            None,
        ] {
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
    fn the_players_own_pak_only_game_starts_with_the_pak_unless_a_choice_is_saved() {
        let players = crate::cli::Knobs {
            players_game: true,
            ..Default::default()
        };
        let pak_only = listed_rom(uses(true, false));
        let nothing_saved = BTreeMap::new();
        assert!(starts_with_controller_pak(
            &players,
            &nothing_saved,
            &pak_only
        ));
        for choice in [false, true] {
            let saved = BTreeMap::from([("controller-pak".to_owned(), choice.into())]);
            assert!(!starts_with_controller_pak(&players, &saved, &pak_only));
        }
        let scripted = crate::cli::Knobs::default();
        assert!(!starts_with_controller_pak(
            &scripted,
            &nothing_saved,
            &pak_only
        ));
        let both = listed_rom(uses(true, true));
        assert!(!starts_with_controller_pak(&players, &nothing_saved, &both));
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
}
