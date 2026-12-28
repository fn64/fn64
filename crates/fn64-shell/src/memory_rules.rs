//! Local user-supplied memory rule file loader (`--memory-rules <PATH>` and
//! `memory-rules = "..."` in `fn64.toml`).
//!
//! Supports two clean-room formats targeting the same versioned IR
//! (`fn64_abi::memory_rules::MemoryRuleGroup`):
//! - **Structured TOML IR (`.toml`)**: full typed IR (`Watch`, `WriteOnce`,
//!   `Freeze`, `Always`/`Eq`/`Ne`/`All`, explicit `sequence-number`, `enabled`,
//!   and optional `gameshark` snippet).
//! - **Documented GameShark / Action Replay text (`.gs`, `.cht`, `.txt`, ...)**:
//!   parsed directly via `fn64_abi::memory_rules::parse_gameshark_rules`.
//!
//! Validation fails closed on the entire file before activating any rule.

use std::io::Read;
use std::path::{Path, PathBuf};

use fn64_abi::memory_rules::{
    parse_gameshark_rules, MemoryRule, MemoryRuleAction, MemoryRuleError, MemoryRuleEvent,
    MemoryRuleGroup, MemoryRulePredicate, MemoryRuleWidth, RdramRuleAddress,
    MEMORY_RULE_IR_VERSION,
};

/// Upper bound on local rule file size (1 MiB) to fail closed on oversized inputs.
pub const MAX_RULE_FILE_BYTES: u64 = 1024 * 1024;

/// Explicit wire format of a local memory-rules file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryRulesFormat {
    Toml,
    GameShark,
}

impl MemoryRulesFormat {
    pub const fn token(self) -> &'static str {
        match self {
            Self::Toml => "toml",
            Self::GameShark => "gameshark",
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "toml" => Some(Self::Toml),
            "gameshark" => Some(Self::GameShark),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MemoryRulesFileError {
    #[error("cannot read memory rules file `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("memory rules file `{path}` exceeds maximum size of {MAX_RULE_FILE_BYTES} bytes")]
    FileTooLarge { path: PathBuf },
    #[error("memory rules file `{path}` is not valid UTF-8: {source}")]
    InvalidUtf8 {
        path: PathBuf,
        #[source]
        source: std::str::Utf8Error,
    },
    #[error("invalid TOML in memory rules file `{path}`: {source}")]
    Toml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid rule field `{field}` in `{path}`: {detail}")]
    InvalidField {
        path: PathBuf,
        field: &'static str,
        detail: String,
    },
    #[error("memory rules validation failed in `{path}`: {source}")]
    Validation {
        path: PathBuf,
        #[source]
        source: MemoryRuleError,
    },
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct TomlRuleFile {
    #[serde(default = "default_ir_version")]
    version: u32,
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    gameshark: Option<String>,
    #[serde(default)]
    rules: Vec<TomlRule>,
}

const fn default_ir_version() -> u32 {
    MEMORY_RULE_IR_VERSION
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct TomlRule {
    rule_id: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
    sequence_number: u64,
    #[serde(default)]
    event: TomlEvent,
    address: toml::Value,
    width: TomlWidth,
    #[serde(default)]
    predicate: Option<TomlPredicate>,
    action: TomlActionKind,
    #[serde(default)]
    value: Option<toml::Value>,
}

#[derive(Debug, Default, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TomlEvent {
    #[default]
    OnViBoundary,
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TomlWidth {
    U8,
    U16,
}

impl From<TomlWidth> for MemoryRuleWidth {
    fn from(value: TomlWidth) -> Self {
        match value {
            TomlWidth::U8 => Self::U8,
            TomlWidth::U16 => Self::U16,
        }
    }
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TomlActionKind {
    Watch,
    WriteOnce,
    Freeze,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct TomlPredicate {
    kind: TomlPredicateKind,
    #[serde(default)]
    address: Option<toml::Value>,
    #[serde(default)]
    width: Option<TomlWidth>,
    #[serde(default)]
    value: Option<toml::Value>,
    #[serde(default)]
    predicates: Vec<TomlPredicate>,
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TomlPredicateKind {
    Always,
    Eq,
    Ne,
    All,
}

/// Read a bounded memory-rules file (<= [`MAX_RULE_FILE_BYTES`]) once as raw
/// bytes so callers can hash and parse the exact same byte slice.
pub fn read_memory_rules_bytes(path: &Path) -> Result<Vec<u8>, MemoryRulesFileError> {
    let file = std::fs::File::open(path).map_err(|source| MemoryRulesFileError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut raw = Vec::new();
    file.take(MAX_RULE_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|source| MemoryRulesFileError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if raw.len() as u64 > MAX_RULE_FILE_BYTES {
        return Err(MemoryRulesFileError::FileTooLarge {
            path: path.to_path_buf(),
        });
    }
    Ok(raw)
}

/// Parse an already-bounded byte slice using an explicit [`MemoryRulesFormat`]
/// and a stable caller-supplied `default_id` (never derived from filesystem paths).
pub fn parse_memory_rules_bytes(
    source_label: &Path,
    format: MemoryRulesFormat,
    default_id: &str,
    bytes: &[u8],
) -> Result<MemoryRuleGroup, MemoryRulesFileError> {
    if bytes.len() as u64 > MAX_RULE_FILE_BYTES {
        return Err(MemoryRulesFileError::FileTooLarge {
            path: source_label.to_path_buf(),
        });
    }
    let raw = std::str::from_utf8(bytes).map_err(|source| MemoryRulesFileError::InvalidUtf8 {
        path: source_label.to_path_buf(),
        source,
    })?;
    match format {
        MemoryRulesFormat::Toml => parse_toml_rules(source_label, default_id, raw),
        MemoryRulesFormat::GameShark => {
            parse_gameshark_rules(default_id.to_owned(), default_id.to_owned(), raw).map_err(
                |source| MemoryRulesFileError::Validation {
                    path: source_label.to_path_buf(),
                    source,
                },
            )
        }
    }
}

/// Load and validate a local user memory rules file (`.toml` IR or GameShark /
/// Action Replay code text) into a [`MemoryRuleGroup`].
pub fn load_memory_rules_file(path: &Path) -> Result<MemoryRuleGroup, MemoryRulesFileError> {
    let bytes = read_memory_rules_bytes(path)?;
    let default_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("local-memory-rules")
        .to_owned();

    let format = if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        MemoryRulesFormat::Toml
    } else {
        MemoryRulesFormat::GameShark
    };

    parse_memory_rules_bytes(path, format, &default_id, &bytes)
}

fn parse_toml_rules(
    path: &Path,
    default_id: &str,
    raw: &str,
) -> Result<MemoryRuleGroup, MemoryRulesFileError> {
    let doc: TomlRuleFile = toml::from_str(raw).map_err(|source| MemoryRulesFileError::Toml {
        path: path.to_path_buf(),
        source,
    })?;
    let group_id = doc.group_id.unwrap_or_else(|| default_id.to_owned());
    let label = doc.label.unwrap_or_else(|| group_id.clone());

    let mut rules = Vec::with_capacity(doc.rules.len());
    for entry in doc.rules {
        let width: MemoryRuleWidth = entry.width.into();
        let raw_addr = parse_u32_toml(path, "address", &entry.address)?;
        let address =
            RdramRuleAddress::parse(raw_addr, width).map_err(|source| {
                MemoryRulesFileError::Validation {
                    path: path.to_path_buf(),
                    source,
                }
            })?;
        let predicate = match entry.predicate {
            None => MemoryRulePredicate::Always,
            Some(pred) => convert_predicate(path, pred)?,
        };
        let action = match (entry.action, entry.value) {
            (TomlActionKind::Watch, None) => MemoryRuleAction::Watch,
            (TomlActionKind::Watch, Some(_)) => {
                return Err(MemoryRulesFileError::InvalidField {
                    path: path.to_path_buf(),
                    field: "value",
                    detail: "watch action must not specify `value`".to_owned(),
                });
            }
            (TomlActionKind::WriteOnce, Some(val)) => {
                let raw_val = parse_u16_toml(path, "value", &val)?;
                let value = width.validate_value(raw_val).map_err(|source| {
                    MemoryRulesFileError::Validation {
                        path: path.to_path_buf(),
                        source,
                    }
                })?;
                MemoryRuleAction::WriteOnce { value }
            }
            (TomlActionKind::Freeze, Some(val)) => {
                let raw_val = parse_u16_toml(path, "value", &val)?;
                let value = width.validate_value(raw_val).map_err(|source| {
                    MemoryRulesFileError::Validation {
                        path: path.to_path_buf(),
                        source,
                    }
                })?;
                MemoryRuleAction::Freeze { value }
            }
            (TomlActionKind::WriteOnce | TomlActionKind::Freeze, None) => {
                return Err(MemoryRulesFileError::InvalidField {
                    path: path.to_path_buf(),
                    field: "value",
                    detail: "write-once and freeze actions require `value`".to_owned(),
                });
            }
        };
        let event = match entry.event {
            TomlEvent::OnViBoundary => MemoryRuleEvent::OnViBoundary,
        };
        rules.push(MemoryRule {
            label: entry.label.unwrap_or_else(|| entry.rule_id.clone()),
            rule_id: entry.rule_id,
            enabled: entry.enabled,
            sequence_number: entry.sequence_number,
            event,
            address,
            width,
            predicate,
            action,
        });
    }

    if let Some(gs_src) = doc.gameshark {
        let gs_group =
            parse_gameshark_rules(group_id.clone(), label.clone(), &gs_src).map_err(|source| {
                MemoryRulesFileError::Validation {
                    path: path.to_path_buf(),
                    source,
                }
            })?;
        let base_seq = rules
            .iter()
            .map(|r| r.sequence_number)
            .max()
            .unwrap_or(0);
        for mut gs_rule in gs_group.rules().iter().cloned() {
            gs_rule.sequence_number = base_seq
                .checked_add(gs_rule.sequence_number)
                .ok_or_else(|| MemoryRulesFileError::InvalidField {
                    path: path.to_path_buf(),
                    field: "sequence-number",
                    detail: "sequence_number overflow combining TOML rules and gameshark block"
                        .to_owned(),
                })?;
            rules.push(gs_rule);
        }
    }

    MemoryRuleGroup::with_version(doc.version, group_id, label, rules).map_err(|source| {
        MemoryRulesFileError::Validation {
            path: path.to_path_buf(),
            source,
        }
    })
}

fn convert_predicate(
    path: &Path,
    pred: TomlPredicate,
) -> Result<MemoryRulePredicate, MemoryRulesFileError> {
    match pred.kind {
        TomlPredicateKind::Always => {
            if pred.address.is_some()
                || pred.width.is_some()
                || pred.value.is_some()
                || !pred.predicates.is_empty()
            {
                return Err(MemoryRulesFileError::InvalidField {
                    path: path.to_path_buf(),
                    field: "predicate",
                    detail: "`always` predicate must not set address, width, value, or predicates"
                        .to_owned(),
                });
            }
            Ok(MemoryRulePredicate::Always)
        }
        TomlPredicateKind::Eq | TomlPredicateKind::Ne => {
            if !pred.predicates.is_empty() {
                return Err(MemoryRulesFileError::InvalidField {
                    path: path.to_path_buf(),
                    field: "predicate.predicates",
                    detail: "`eq`/`ne` predicate cannot carry nested `predicates`".to_owned(),
                });
            }
            let addr_val = pred.address.ok_or_else(|| MemoryRulesFileError::InvalidField {
                path: path.to_path_buf(),
                field: "predicate.address",
                detail: "`eq`/`ne` predicate requires `address`".to_owned(),
            })?;
            let width: MemoryRuleWidth = pred
                .width
                .ok_or_else(|| MemoryRulesFileError::InvalidField {
                    path: path.to_path_buf(),
                    field: "predicate.width",
                    detail: "`eq`/`ne` predicate requires `width`".to_owned(),
                })?
                .into();
            let val_raw = pred.value.ok_or_else(|| MemoryRulesFileError::InvalidField {
                path: path.to_path_buf(),
                field: "predicate.value",
                detail: "`eq`/`ne` predicate requires `value`".to_owned(),
            })?;
            let raw_addr = parse_u32_toml(path, "predicate.address", &addr_val)?;
            let raw_val = parse_u16_toml(path, "predicate.value", &val_raw)?;
            let res = match pred.kind {
                TomlPredicateKind::Eq => MemoryRulePredicate::eq(raw_addr, width, raw_val),
                TomlPredicateKind::Ne => MemoryRulePredicate::ne(raw_addr, width, raw_val),
                _ => unreachable!(),
            };
            res.map_err(|source| MemoryRulesFileError::Validation {
                path: path.to_path_buf(),
                source,
            })
        }
        TomlPredicateKind::All => {
            if pred.address.is_some() || pred.width.is_some() || pred.value.is_some() {
                return Err(MemoryRulesFileError::InvalidField {
                    path: path.to_path_buf(),
                    field: "predicate",
                    detail: "`all` predicate must not set address, width, or value".to_owned(),
                });
            }
            let mut sub = Vec::with_capacity(pred.predicates.len());
            for child in pred.predicates {
                sub.push(convert_predicate(path, child)?);
            }
            Ok(MemoryRulePredicate::All(sub))
        }
    }
}

fn parse_u32_toml(
    path: &Path,
    field: &'static str,
    value: &toml::Value,
) -> Result<u32, MemoryRulesFileError> {
    match value {
        toml::Value::Integer(n) => u32::try_from(*n).map_err(|_| MemoryRulesFileError::InvalidField {
            path: path.to_path_buf(),
            field,
            detail: format!("integer {n} out of u32 range"),
        }),
        toml::Value::String(s) => {
            let trimmed = s.trim();
            let stripped = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"));
            match stripped {
                Some(hex) => u32::from_str_radix(&hex.replace('_', ""), 16),
                None => trimmed.replace('_', "").parse::<u32>(),
            }
            .map_err(|_| MemoryRulesFileError::InvalidField {
                path: path.to_path_buf(),
                field,
                detail: format!("invalid u32 literal `{s}`"),
            })
        }
        _ => Err(MemoryRulesFileError::InvalidField {
            path: path.to_path_buf(),
            field,
            detail: "expected integer or hex string".to_owned(),
        }),
    }
}

fn parse_u16_toml(
    path: &Path,
    field: &'static str,
    value: &toml::Value,
) -> Result<u16, MemoryRulesFileError> {
    let wide = parse_u32_toml(path, field, value)?;
    u16::try_from(wide).map_err(|_| MemoryRulesFileError::InvalidField {
        path: path.to_path_buf(),
        field,
        detail: format!("value {wide:#x} exceeds u16 range"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_gameshark_file_and_rejects_invalid_before_activation() {
        let dir = tempfile::tempdir().unwrap();
        let valid_path = dir.path().join("synthetic.gs");
        std::fs::write(
            &valid_path,
            "# Synthetic local codes\nD0100000 0001\n81100010 1234\nA0200004 00FF\n",
        )
        .unwrap();
        let group = load_memory_rules_file(&valid_path).expect("valid .gs file loads");
        assert_eq!(group.rules().len(), 2);
        assert!(group.active_simulation_rules_digest().is_some());

        let bad_path = dir.path().join("bad.gs");
        std::fs::write(&bad_path, "80100000 0001\n88100004 0002\n").unwrap();
        let err = load_memory_rules_file(&bad_path).unwrap_err();
        assert!(matches!(
            err,
            MemoryRulesFileError::Validation {
                source: MemoryRuleError::UnsupportedOpcode { opcode: 0x88, .. },
                ..
            }
        ));
    }

    #[test]
    fn loads_structured_toml_ir_and_rejects_mmio_or_rom_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rules.toml");
        std::fs::write(
            &path,
            r#"
version = 1
group-id = "synthetic-toml"
label = "Synthetic TOML Rules"

[[rules]]
rule-id = "watch-counter"
sequence-number = 1
address = "0x8010_0000"
width = "u16"
action = "watch"

[[rules]]
rule-id = "once-flag"
sequence-number = 2
address = "0x8010_0004"
width = "u8"
action = "write-once"
value = "0x42"
[rules.predicate]
kind = "eq"
address = "0x8010_0000"
width = "u16"
value = "0x0001"
"#,
        )
        .unwrap();
        let group = load_memory_rules_file(&path).expect("valid TOML IR loads");
        assert_eq!(group.rules().len(), 2);
        assert_eq!(group.rules()[0].action, MemoryRuleAction::Watch);
        assert_eq!(
            group.rules()[1].action,
            MemoryRuleAction::WriteOnce { value: 0x42 }
        );
        assert!(group.active_simulation_rules_digest().is_some());

        // Reject MMIO address in TOML
        let mmio_path = dir.path().join("mmio.toml");
        std::fs::write(
            &mmio_path,
            r#"
version = 1
[[rules]]
rule-id = "bad-mmio"
sequence-number = 1
address = "0xA400_0000"
width = "u8"
action = "freeze"
value = 1
"#,
        )
        .unwrap();
        assert!(matches!(
            load_memory_rules_file(&mmio_path),
            Err(MemoryRulesFileError::Validation {
                source: MemoryRuleError::MmioAddressNotAllowed {
                    raw_address: 0xA400_0000
                },
                ..
            })
        ));

        // Reject ROM address in TOML
        let rom_path = dir.path().join("rom.toml");
        std::fs::write(
            &rom_path,
            r#"
version = 1
[[rules]]
rule-id = "bad-rom"
sequence-number = 1
address = "0xB000_0000"
width = "u8"
action = "freeze"
value = 1
"#,
        )
        .unwrap();
        assert!(matches!(
            load_memory_rules_file(&rom_path),
            Err(MemoryRulesFileError::Validation {
                source: MemoryRuleError::NonRdramAddress {
                    raw_address: 0xB000_0000
                },
                ..
            })
        ));
    }
}
