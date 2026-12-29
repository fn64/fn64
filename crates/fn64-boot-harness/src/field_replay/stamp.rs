use fn64_runtime::multiplayer::wire::SIMULATION_PROTOCOL_VERSION;
use serde::{Deserialize, Serialize};
use std::{fmt::Write, io};

pub const TIMING_REVISION: &str = fn64_runtime::TimingRevision::PLAY.name();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayClock {
    LinkedC,
    Rust(fn64_runtime::TimingRevision),
}

impl ReplayClock {
    pub const fn name(self) -> &'static str {
        match self {
            Self::LinkedC => "linked-c",
            Self::Rust(revision) => revision.name(),
        }
    }
}

/// A recording belongs to one input file and one simulation policy. The
/// normalized cartridge identity is kept separately by the enclosing record.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TimingStamp {
    protocol: u16,
    timing_revision: String,
    policy_digest: String,
    raw_file_key: String,
}

impl TimingStamp {
    pub fn current(
        file_sha256: &str,
        policy_digest: [u8; 32],
        clock: ReplayClock,
    ) -> io::Result<Self> {
        if file_sha256.len() != 64
            || !file_sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected lowercase file SHA-256",
            ));
        }
        let mut hex = String::with_capacity(64);
        for byte in policy_digest {
            write!(hex, "{byte:02x}").unwrap();
        }
        Ok(Self {
            protocol: SIMULATION_PROTOCOL_VERSION,
            timing_revision: clock.name().into(),
            raw_file_key: file_sha256[..12].into(),
            policy_digest: hex,
        })
    }

    pub fn verify(&self, stored: &Self) -> io::Result<()> {
        if self != stored {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "timing stamp mismatch: record again for this file, protocol and policy",
            ));
        }
        Ok(())
    }
}

/// Shared headless boot policy. Player input and the run length are separate.
#[derive(Serialize)]
pub struct HeadlessPolicy<'a> {
    save_type: &'a str,
    pub host_kernel: bool,
    pub controller_pak: bool,
    /// Left out when false, so a stamp from before there was a choice stays the same.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub rumble_pak: bool,
    pub diag_entry_count: Option<u32>,
    pub diag_ipl3_stage2: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub diag_flashcart: bool,
    pub initial_save_digest: Option<[u8; 32]>,
    pub initial_pak_digest: Option<[u8; 32]>,
    pub native_artifact: Option<[u8; 32]>,
    /// `None` for the policy that stamps from before this field meant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rdp_retirement: Option<&'static str>,
    /// See [`fn64_runtime::CacheModel::stamp`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caches: Option<&'static str>,
}

impl<'a> HeadlessPolicy<'a> {
    pub fn dynamic(save_type: &'a str) -> Self {
        Self {
            save_type,
            host_kernel: false,
            controller_pak: false,
            rumble_pak: false,
            diag_entry_count: None,
            diag_ipl3_stage2: false,
            diag_flashcart: false,
            initial_save_digest: None,
            initial_pak_digest: None,
            native_artifact: None,
            rdp_retirement: fn64_abi::rdp_retirement_policy().stamp(),
            caches: None,
        }
    }

    pub fn digest(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(b"fn64-headless-v1:profile-ports:wgpu-320x240-post-vi:raw-dpc:lle:");
        hash.update(TIMING_REVISION);
        hash.update(serde_json::to_vec(self).expect("headless policy"));
        hash.finalize().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_simulation_choice_binds_the_stamp() {
        let mut policy = HeadlessPolicy::dynamic("None");
        let base = policy.digest();
        let changes: [fn(&mut HeadlessPolicy<'_>); 11] = [
            |p: &mut HeadlessPolicy<'_>| p.host_kernel = true,
            |p| p.controller_pak = true,
            |p| p.rumble_pak = true,
            |p| p.diag_entry_count = Some(0),
            |p| p.diag_ipl3_stage2 = true,
            |p| p.diag_flashcart = true,
            |p| p.initial_save_digest = Some([0; 32]),
            |p| p.initial_pak_digest = Some([0; 32]),
            |p| p.native_artifact = Some([0; 32]),
            |p| p.rdp_retirement = Some("another policy"),
            |p| p.caches = fn64_runtime::CacheModel::Exact.stamp(),
        ];
        for change in changes {
            change(&mut policy);
            assert_ne!(base, policy.digest());
            policy = HeadlessPolicy::dynamic("None");
        }
        assert_ne!(base, HeadlessPolicy::dynamic("SramBanked").digest());
    }

    #[test]
    fn exact_repeat_rejects_recordings_from_before_dirty_repeat_writeback() {
        use fn64_runtime::CacheModel;
        let stamp = |caches| {
            let mut policy = HeadlessPolicy::dynamic("None");
            policy.caches = caches;
            let clock = ReplayClock::Rust(CacheModel::Exact.timing_revision());
            TimingStamp::current(&"ab".repeat(32), policy.digest(), clock).unwrap()
        };
        let current = stamp(CacheModel::Exact.stamp());
        current.verify(&stamp(Some("exact-v3"))).unwrap();
        assert!(current.verify(&stamp(Some("exact-v2"))).is_err());
        assert!(current.verify(&stamp(CacheModel::Coherent.stamp())).is_err());
    }

    #[test]
    fn recordings_of_the_first_issue_and_block_clocks_are_refused() {
        use fn64_runtime::TimingRevision::{Block, Issue};
        let stored = |name: &str| -> TimingStamp {
            serde_json::from_str(&format!(
                r#"{{"protocol":{SIMULATION_PROTOCOL_VERSION},"timing_revision":"{name}","policy_digest":"{}","raw_file_key":"abababababab"}}"#,
                "00".repeat(32)
            ))
            .unwrap()
        };
        let current = |revision| {
            TimingStamp::current(&"ab".repeat(32), [0; 32], ReplayClock::Rust(revision)).unwrap()
        };
        assert!(current(Issue).verify(&stored("issue")).is_err());
        assert!(current(Issue).verify(&stored("block")).is_err());
        current(Issue).verify(&stored(Issue.name())).unwrap();
        assert!(current(Block).verify(&stored("block")).is_err());
        current(Block).verify(&stored(Block.name())).unwrap();
    }

    #[test]
    fn a_stamp_without_later_choices_is_the_same_bytes_as_before_there_were_any() {
        use sha2::{Digest, Sha256};
        let zeros = ["0"; 32].join(",");
        let ones = ["1"; 32].join(",");
        let twos = ["2"; 32].join(",");
        let old = |save_type| HeadlessPolicy {
            rdp_retirement: None,
            ..HeadlessPolicy::dynamic(save_type)
        };
        let mut full = old("SramBanked");
        full.host_kernel = true;
        full.controller_pak = true;
        full.diag_entry_count = Some(7);
        full.diag_ipl3_stage2 = true;
        full.initial_save_digest = Some([0; 32]);
        full.initial_pak_digest = Some([1; 32]);
        full.native_artifact = Some([2; 32]);
        let before = [
            (
                old("None"),
                r#"{"save_type":"None","host_kernel":false,"controller_pak":false,"diag_entry_count":null,"diag_ipl3_stage2":false,"initial_save_digest":null,"initial_pak_digest":null,"native_artifact":null}"#.to_owned(),
            ),
            (
                full,
                format!(
                    r#"{{"save_type":"SramBanked","host_kernel":true,"controller_pak":true,"diag_entry_count":7,"diag_ipl3_stage2":true,"initial_save_digest":[{zeros}],"initial_pak_digest":[{ones}],"native_artifact":[{twos}]}}"#
                ),
            ),
        ];
        for (policy, policy_bytes) in before {
            let hashed = format!(
                "fn64-headless-v1:profile-ports:wgpu-320x240-post-vi:raw-dpc:lle:{TIMING_REVISION}{policy_bytes}"
            );
            let digest = Sha256::digest(hashed.as_bytes());
            let clock = ReplayClock::Rust(fn64_runtime::TimingRevision::PLAY);
            let stamp = TimingStamp::current(&"ab".repeat(32), policy.digest(), clock).unwrap();
            assert_eq!(
                serde_json::to_string(&stamp).unwrap(),
                format!(
                    r#"{{"protocol":{SIMULATION_PROTOCOL_VERSION},"timing_revision":"{TIMING_REVISION}","policy_digest":"{digest:x}","raw_file_key":"abababababab"}}"#
                )
            );
        }
    }
}
