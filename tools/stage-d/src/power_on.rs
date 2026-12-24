//! What a run began with, for its record: the cartridge save and the Controller Pak at power-on,
//! and the timing stamp that binds them to the build's guest clock, its boot policy and the ROM file.

use fn64_boot_harness::field_replay::{HeadlessPolicy, TimingStamp};
use serde::Serialize;

/// What a device held. No pak is written as "none", never left out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Held {
    None,
    Blank,
    /// Of the contents, in lowercase hex.
    Sha256(String),
}

impl Held {
    fn digest(&self) -> Option<[u8; 32]> {
        let Self::Sha256(hex) = self else { return None };
        Some(std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("a SHA-256 in hex")))
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PowerOn {
    /// The device the boot opened, whoever chose it.
    pub save_type: String,
    pub save: Held,
    pub controller_pak: Held,
}

impl PowerOn {
    pub fn stamp(&self, rom_file_sha256: &str, host_kernel: bool, entry_count: Option<u32>) -> TimingStamp {
        let mut policy = HeadlessPolicy::dynamic(&self.save_type);
        policy.host_kernel = host_kernel;
        policy.diag_entry_count = entry_count;
        policy.controller_pak = self.controller_pak != Held::None;
        policy.initial_save_digest = self.save.digest();
        policy.initial_pak_digest = self.controller_pak.digest();
        TimingStamp::current(rom_file_sha256, policy.digest()).expect("a SHA-256 in hex")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(byte: &str) -> Held {
        Held::Sha256(byte.repeat(32))
    }

    #[test]
    fn a_digest_is_read_as_its_bytes() {
        let hex: String = (0..32).map(|i| format!("{i:02x}")).collect();
        assert_eq!(Held::Sha256(hex).digest(), Some(std::array::from_fn(|i| i as u8)));
        assert_eq!((Held::None.digest(), Held::Blank.digest()), (None, None));
    }

    #[test]
    fn everything_a_run_began_with_is_in_its_stamp() {
        let rom = "a".repeat(64);
        let blank = PowerOn { save_type: "SramBanked".into(), save: Held::Blank, controller_pak: Held::None };
        let stamp = |change: fn(&mut PowerOn)| {
            let mut other = blank.clone();
            change(&mut other);
            other.stamp(&rom, false, None)
        };
        let stamps = [
            stamp(|_| {}),
            stamp(|p| p.save_type = "FlashRam".into()),
            stamp(|p| p.save = sha("11")),
            stamp(|p| p.save = sha("22")),
            stamp(|p| p.controller_pak = Held::Blank),
            stamp(|p| p.controller_pak = sha("11")),
            blank.stamp(&rom, true, None),
            blank.stamp(&rom, false, Some(0)),
            blank.stamp(&"b".repeat(64), false, None),
        ];
        for (i, a) in stamps.iter().enumerate() {
            assert!(stamps[..i].iter().all(|b| a != b), "{i}");
        }
        assert_eq!(stamps[0], stamp(|_| {}));
    }
}
