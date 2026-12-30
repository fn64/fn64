//! Room policy wire format. Derive disclosure from the exact code sections;
//! never accept a second, independently editable list of names.
use super::Hex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// Even with JSON escaping this leaves room in a control frame for the roster.
pub const MAX_SYNCED_CHEAT_BYTES: usize = 4096;
const MAX_LABELS: usize = 32;
const MAX_LABEL_BYTES: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnlineCheatsPolicy {
    #[default]
    Disallowed,
    HostSynced(HostSyncedCheats),
}

impl OnlineCheatsPolicy {
    pub fn synced(&self) -> Option<&HostSyncedCheats> {
        match self {
            Self::Disallowed => None,
            Self::HostSynced(cheats) => Some(cheats),
        }
    }

    /// The ABI digest intentionally omits labels. Consent covers both that
    /// simulation identity and the exact disclosure for this game.
    pub(super) fn binding(&self, rom: Option<Hex<32>>, revision: u64) -> Hex<32> {
        let mut hash = Sha256::new();
        hash.update(b"fn64.room.cheats.v1\0");
        hash.update(revision.to_le_bytes());
        hash.update([u8::from(rom.is_some()), u8::from(self.synced().is_some())]);
        if let Some(rom) = rom {
            hash.update(rom.0);
        }
        if let Some(cheats) = self.synced() {
            hash.update(cheats.digest().0);
            hash.update(cheats.source().as_bytes());
        }
        Hex(hash.finalize().into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    source: String,
    digest: Hex<32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Payload", into = "Payload")]
pub struct HostSyncedCheats {
    payload: Payload,
    labels: Vec<String>,
}

impl HostSyncedCheats {
    pub fn new(source: String, digest: Hex<32>) -> Result<Self, &'static str> {
        Payload { source, digest }.try_into()
    }

    pub fn validate_label(label: &str) -> Result<(), &'static str> {
        if label.is_empty()
            || label.len() > MAX_LABEL_BYTES
            || label.trim() != label
            || !label.bytes().all(|b| (32..=126).contains(&b))
            || ["[", "]", "#", ";", "//", "--"]
                .iter()
                .any(|s| label.contains(s))
        {
            return Err("Use printable ASCII cheat names up to 64 characters without brackets or comment markers.");
        }
        Ok(())
    }

    pub fn source(&self) -> &str {
        &self.payload.source
    }

    pub fn digest(&self) -> Hex<32> {
        self.payload.digest
    }

    pub fn labels(&self) -> &[String] {
        &self.labels
    }
}

impl From<HostSyncedCheats> for Payload {
    fn from(value: HostSyncedCheats) -> Self {
        value.payload
    }
}

impl TryFrom<Payload> for HostSyncedCheats {
    type Error = &'static str;

    fn try_from(payload: Payload) -> Result<Self, Self::Error> {
        let source = &payload.source;
        if source.len() > MAX_SYNCED_CHEAT_BYTES {
            return Err("Host cheats exceed the 4096-byte sharing limit.");
        }
        let mut labels = Vec::new();
        let mut has_write = false;
        for line in source.split_terminator('\n') {
            if let Some(label) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                if !labels.is_empty() && !has_write {
                    return Err("Each cheat needs a complete write.");
                }
                if labels.len() >= MAX_LABELS {
                    return Err("Share at most 32 enabled cheats.");
                }
                Self::validate_label(label)?;
                labels.push(label.to_owned());
                has_write = false;
                continue;
            }
            if labels.is_empty()
                || line.len() != 13
                || !line.bytes().enumerate().all(|(i, b)| {
                    if i == 8 {
                        b == b' '
                    } else {
                        b.is_ascii_hexdigit() && !b.is_ascii_lowercase()
                    }
                })
            {
                return Err("Expected labeled GameShark codes in uppercase hexadecimal.");
            }
            has_write = match &line[..2] {
                "80" | "81" | "A0" | "A1" => true,
                "50" | "D0" | "D1" | "D2" | "D3" => false,
                "88" | "89" => return Err("GS button codes (88/89) cannot be synced online."),
                _ => return Err("Unsupported online GameShark opcode."),
            };
        }
        if !source.ends_with('\n') || !has_write {
            return Err("Each cheat needs a complete write.");
        }
        Ok(Self { payload, labels })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_cheats_wire_rejects_bad_names_size_and_local_opcodes() {
        let valid = "[Boost]\n80100000 0001\n";
        for source in [
            valid.repeat(MAX_LABELS + 1),
            format!("[{}]\n80100000 0001\n", "A".repeat(MAX_LABEL_BYTES + 1)),
            format!("[Name]\n{}", "80100000 0001\n".repeat(300)),
            valid.replace("Boost", "bad\tname"),
            valid.replace("Boost", "bad\u{202e}"),
            valid.replace("Boost", ""),
            valid.replace("80", "88"),
            valid.replace("80", "89"),
            valid.replace("80", "FF"),
            valid.replace("80", "D0"),
        ] {
            let payload = Payload {
                source,
                digest: Hex([1; 32]),
            };
            let wire = serde_json::to_vec(&payload).unwrap();
            assert!(serde_json::from_slice::<HostSyncedCheats>(&wire).is_err());
        }
    }
}
