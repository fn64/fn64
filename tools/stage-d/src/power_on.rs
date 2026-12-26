//! What a run began with, for its record: the cartridge save and what was in controller port 1,
//! and the timing stamp that binds them to the build's guest clock, its boot policy and the ROM file.

use fn64_boot_harness::field_replay::{HeadlessPolicy, ReplayClock, TimingStamp};
use serde::Serialize;

/// What a device held. An empty port is written as "none", never left out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Held {
    None,
    /// A Rumble Pak, which holds nothing.
    Rumble,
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
    /// "blank" and a digest are a Controller Pak's.
    pub accessory: Held,
}

impl PowerOn {
    pub fn stamp(&self, rom_file_sha256: &str, host_kernel: bool, entry_count: Option<u32>) -> TimingStamp {
        let policy = self.policy(host_kernel, entry_count);
        let clock = ReplayClock::Rust(fn64_runtime::TimingRevision::PLAY);
        TimingStamp::current(rom_file_sha256, policy.digest(), clock).expect("a SHA-256 in hex")
    }

    fn policy(&self, host_kernel: bool, entry_count: Option<u32>) -> HeadlessPolicy<'_> {
        let mut policy = HeadlessPolicy::dynamic(&self.save_type);
        policy.host_kernel = host_kernel;
        policy.diag_entry_count = entry_count;
        policy.controller_pak = matches!(self.accessory, Held::Blank | Held::Sha256(_));
        policy.rumble_pak = self.accessory == Held::Rumble;
        policy.initial_save_digest = self.save.digest();
        policy.initial_pak_digest = self.accessory.digest();
        policy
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
        let blank = PowerOn { save_type: "SramBanked".into(), save: Held::Blank, accessory: Held::None };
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
            stamp(|p| p.accessory = Held::Rumble),
            stamp(|p| p.accessory = Held::Blank),
            stamp(|p| p.accessory = sha("11")),
            blank.stamp(&rom, true, None),
            blank.stamp(&rom, false, Some(0)),
            blank.stamp(&"b".repeat(64), false, None),
        ];
        for (i, a) in stamps.iter().enumerate() {
            assert!(stamps[..i].iter().all(|b| a != b), "{i}");
        }
        assert_eq!(stamps[0], stamp(|_| {}));
    }
    /// Only a Rumble Pak adds a key: the others are written as before there was one. The boot
    /// harness pins how these bytes become a stamp.
    #[test]
    fn a_start_without_a_rumble_pak_is_stamped_as_before_there_was_one() {
        let elevens = ["17"; 32].join(",");
        let rdp_retirement = fn64_abi::rdp_retirement_policy()
            .stamp()
            .map_or_else(String::new, |name| format!(r#","rdp_retirement":"{name}""#));
        let starts = [
            (Held::None, "false", "null".to_owned()),
            (Held::Blank, "true", "null".to_owned()),
            (sha("11"), "true", format!("[{elevens}]")),
            (Held::Rumble, r#"false,"rumble_pak":true"#, "null".to_owned()),
        ];
        for (accessory, pak, pak_digest) in starts {
            let start = PowerOn { save_type: "SramBanked".into(), save: Held::Blank, accessory };
            assert_eq!(
                serde_json::to_string(&start.policy(false, None)).unwrap(),
                format!(
                    r#"{{"save_type":"SramBanked","host_kernel":false,"controller_pak":{pak},"diag_entry_count":null,"diag_ipl3_stage2":false,"initial_save_digest":null,"initial_pak_digest":{pak_digest},"native_artifact":null{rdp_retirement}}}"#
                )
            );
        }
    }
}
