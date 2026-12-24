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
    pub fn current(file_sha256: &str, policy_digest: [u8; 32]) -> io::Result<Self> {
        Self::for_clock(
            file_sha256,
            policy_digest,
            ReplayClock::Rust(fn64_runtime::TimingRevision::PLAY),
        )
    }

    pub fn for_clock(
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
    pub diag_entry_count: Option<u32>,
    pub diag_ipl3_stage2: bool,
    pub initial_save_digest: Option<[u8; 32]>,
    pub initial_pak_digest: Option<[u8; 32]>,
    pub native_artifact: Option<[u8; 32]>,
}

impl<'a> HeadlessPolicy<'a> {
    pub fn dynamic(save_type: &'a str) -> Self {
        Self {
            save_type,
            host_kernel: false,
            controller_pak: false,
            diag_entry_count: None,
            diag_ipl3_stage2: false,
            initial_save_digest: None,
            initial_pak_digest: None,
            native_artifact: None,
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
        let changes: [fn(&mut HeadlessPolicy<'_>); 7] = [
            |p: &mut HeadlessPolicy<'_>| p.host_kernel = true,
            |p| p.controller_pak = true,
            |p| p.diag_entry_count = Some(0),
            |p| p.diag_ipl3_stage2 = true,
            |p| p.initial_save_digest = Some([0; 32]),
            |p| p.initial_pak_digest = Some([0; 32]),
            |p| p.native_artifact = Some([0; 32]),
        ];
        for change in changes {
            change(&mut policy);
            assert_ne!(base, policy.digest());
            policy = HeadlessPolicy::dynamic("None");
        }
        assert_ne!(base, HeadlessPolicy::dynamic("SramBanked").digest());
    }
}
