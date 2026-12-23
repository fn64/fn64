//! Only an explicit Controller Pak declaration is actionable. Cartridge
//! hardware remains the responsibility of the separate save manifest.
use crate::driver::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Declaration {
    controller_pak: Option<bool>,
}

#[derive(Deserialize)]
struct Document {
    schema: String,
    carts: BTreeMap<String, Declaration>,
}

pub struct Table {
    document: Document,
    sha256: String,
}

#[derive(Serialize)]
pub struct Binding {
    source_sha256: String,
    declared: Option<bool>,
    pub controller_pak: bool,
}

impl Table {
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let document: Document = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if document.schema != "fn64.save-chips.v1"
            || document.carts.keys().any(|k| {
                k.len() != 64
                    || !k
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
        {
            return Err("expected fn64.save-chips.v1 with full SHA-256 keys".into());
        }
        Ok(Self {
            document,
            sha256: format!("{:x}", Sha256::digest(bytes)),
        })
    }

    pub fn bind(self, digest: &str, policy: &Policy) -> Binding {
        let declared = self.document.carts.get(digest).and_then(|row| row.controller_pak);
        Binding {
            source_sha256: self.sha256,
            declared,
            controller_pak: policy.attach_declared_pak() && declared == Some(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_positive_declarations_with_opt_in_attach() {
        let key = "1".repeat(64);
        let old = Policy::parse(include_str!("../policy/explore.toml")).unwrap();
        let new = Policy::parse(include_str!("../policy/explore-v4.toml")).unwrap();
        for value in ["true", "false", "null", "1"] {
            let json = format!(
                r#"{{"schema":"fn64.save-chips.v1","carts":{{"{key}":{{"controller_pak":{value}}}}}}}"#
            );
            let table = || Table::parse(json.as_bytes());
            if value == "1" {
                assert!(table().is_err());
            } else {
                assert!(!table().unwrap().bind(&key, &old).controller_pak);
                assert!(!table().unwrap().bind(&"2".repeat(64), &new).controller_pak);
                assert_eq!(table().unwrap().bind(&key, &new).controller_pak, value == "true");
            }
        }
    }
}
