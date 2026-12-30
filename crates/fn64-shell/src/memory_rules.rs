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

/// One labeled GameShark cheat entry in a per-ROM offline rules file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheatEntry {
    pub label: String,
    pub enabled: bool,
    pub lines: Vec<String>,
}

/// Per-ROM offline GameShark cheats collection stored as a standard `.gs` file
/// (`<data_dir>/fn64/cheats/<rom_sha256>.gs`). Disabled entries are persisted as
/// `# [disabled] [Label]` + `# <code>` comments so the file remains directly
/// parseable by [`load_memory_rules_file`] without modifying the base ROM.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameSharkCheatSheet {
    pub entries: Vec<CheatEntry>,
}

const DISABLED_HEADER_PREFIX: &str = "# [disabled] [";

impl GameSharkCheatSheet {
    pub fn load_from_file(path: &Path) -> std::io::Result<Self> {
        let raw = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        Ok(Self::parse_sheet(&raw))
    }

    pub fn parse_sheet(raw: &str) -> Self {
        let entries = Self::parse_sheet_items(raw, &[])
            .into_iter()
            .map(|(entry, _)| entry)
            .collect();
        Self { entries }
    }

    fn parse_sheet_items(raw: &str, existing: &[CheatEntry]) -> Vec<(CheatEntry, bool)> {
        let mut out: Vec<(CheatEntry, bool)> = Vec::new();
        let mut current: Option<(CheatEntry, bool)> = None;

        let flush = |current: &mut Option<(CheatEntry, bool)>, out: &mut Vec<(CheatEntry, bool)>| {
            if let Some((entry, explicit)) = current.take() {
                if !entry.lines.is_empty() {
                    out.push((entry, explicit));
                }
            }
        };

        for raw_line in raw.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix(DISABLED_HEADER_PREFIX) {
                if let Some(label) = rest.strip_suffix(']') {
                    flush(&mut current, &mut out);
                    let label_text = label.trim();
                    let (label, explicit) = if label_text.is_empty() {
                        (next_unnamed_label(existing, &out), false)
                    } else {
                        (label_text.to_owned(), true)
                    };
                    current = Some((
                        CheatEntry {
                            label,
                            enabled: false,
                            lines: Vec::new(),
                        },
                        explicit,
                    ));
                    continue;
                }
            }
            if let Some(commented) = trimmed.strip_prefix('#') {
                if let Some((entry, _)) = current.as_mut().filter(|(e, _)| !e.enabled) {
                    let code_line = strip_gs_comment(commented).trim();
                    if let Some(normalized) = normalize_gameshark_pair_line(code_line) {
                        entry.lines.push(normalized);
                    }
                }
                continue;
            }
            // Strip trailing inline comments (`#`, `;`, `//`, `--`) identically
            // to `fn64_abi::memory_rules::parse_gameshark_rules` before parsing.
            let stripped = strip_gs_comment(raw_line).trim();
            if stripped.is_empty() {
                continue;
            }
            if let Some(rest) = stripped.strip_prefix('[') {
                if let Some(label) = rest.strip_suffix(']') {
                    flush(&mut current, &mut out);
                    let label_text = label.trim();
                    let (label, explicit) = if label_text.is_empty() {
                        (next_unnamed_label(existing, &out), false)
                    } else {
                        (label_text.to_owned(), true)
                    };
                    current = Some((
                        CheatEntry {
                            label,
                            enabled: true,
                            lines: Vec::new(),
                        },
                        explicit,
                    ));
                    continue;
                }
            }
            if let Some(normalized) = normalize_gameshark_pair_line(stripped) {
                let (entry, _) = current.get_or_insert_with(|| {
                    (
                        CheatEntry {
                            label: next_unnamed_label(existing, &out),
                            enabled: true,
                            lines: Vec::new(),
                        },
                        false,
                    )
                });
                entry.lines.push(normalized);
            }
        }
        flush(&mut current, &mut out);
        out
    }

    /// Validate `source` through `parse_gameshark_rules` (failing closed on any
    /// invalid opcode, malformed line, or non-RDRAM address), merge labeled and
    /// unlabeled blocks into a candidate sheet (never overwriting an existing
    /// unnamed `"Code N"` entry on consecutive unlabeled pastes), and validate
    /// the exact serialized output before mutating `self`.
    pub fn add_block(&mut self, source: &str) -> Result<usize, MemoryRuleError> {
        let parsed = parse_gameshark_rules("offline-cheats", "Offline Cheats", source)?;
        if parsed.rules().is_empty() {
            return Err(MemoryRuleError::MalformedCodeLine {
                line: 1,
                detail: "no valid GameShark code lines found".to_owned(),
            });
        }
        let added_items = Self::parse_sheet_items(source, &self.entries);
        if added_items.is_empty() {
            return Err(MemoryRuleError::MalformedCodeLine {
                line: 1,
                detail: "no valid GameShark code lines found".to_owned(),
            });
        }
        let mut candidate = self.clone();
        let mut count = 0usize;
        for (incoming, explicit_label) in added_items {
            if explicit_label {
                if let Some(existing) = candidate
                    .entries
                    .iter_mut()
                    .find(|entry| entry.label.eq_ignore_ascii_case(&incoming.label))
                {
                    existing.lines = incoming.lines;
                    existing.enabled = true;
                    count += 1;
                    continue;
                }
            }
            candidate.entries.push(incoming);
            count += 1;
        }
        // Validate the exact serialized sheet text that will be persisted.
        let rendered = candidate.to_gs_text();
        let revalidated = parse_gameshark_rules("offline-cheats", "Offline Cheats", &rendered)?;
        if revalidated.rules().is_empty() {
            return Err(MemoryRuleError::MalformedCodeLine {
                line: 1,
                detail: "no valid GameShark code lines found".to_owned(),
            });
        }
        self.entries = candidate.entries;
        Ok(count)
    }

    /// Toggle an existing entry on or off. When enabling, revalidates the exact
    /// serialized sheet text through `parse_gameshark_rules` before mutating so
    /// invalid disabled codes on disk can never be enabled.
    pub fn set_enabled(&mut self, label: &str, enabled: bool) -> Result<bool, MemoryRuleError> {
        let Some(idx) = self.entries.iter().position(|e| e.label == label) else {
            return Ok(false);
        };
        if self.entries[idx].enabled == enabled {
            return Ok(false);
        }
        if enabled {
            let mut candidate = self.clone();
            candidate.entries[idx].enabled = true;
            // Validate both the single block and the full rendered sheet.
            let single = Self {
                entries: vec![candidate.entries[idx].clone()],
            };
            let single_parsed =
                parse_gameshark_rules("offline-cheats", "Offline Cheats", &single.to_gs_text())?;
            if single_parsed.rules().is_empty() {
                return Err(MemoryRuleError::MalformedCodeLine {
                    line: 1,
                    detail: "no valid GameShark code lines found".to_owned(),
                });
            }
            parse_gameshark_rules("offline-cheats", "Offline Cheats", &candidate.to_gs_text())?;
            self.entries = candidate.entries;
        } else {
            self.entries[idx].enabled = false;
        }
        Ok(true)
    }

    pub fn remove(&mut self, label: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.label != label);
        self.entries.len() != before
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn has_enabled_rules(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.enabled && !entry.lines.is_empty())
    }

    pub fn to_gs_text(&self) -> String {
        let mut out = String::new();
        for (idx, entry) in self.entries.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            if entry.enabled {
                out.push('[');
                out.push_str(&entry.label);
                out.push_str("]\n");
                for line in &entry.lines {
                    out.push_str(line);
                    out.push('\n');
                }
            } else {
                out.push_str(DISABLED_HEADER_PREFIX);
                out.push_str(&entry.label);
                out.push_str("]\n");
                for line in &entry.lines {
                    out.push_str("# ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        out
    }

    pub fn save_to_file(&self, path: &Path) -> std::io::Result<()> {
        if self.entries.is_empty() {
            match std::fs::remove_file(path) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err),
            }
        }
        let rendered = self.to_gs_text();
        parse_gameshark_rules("offline-cheats", "Offline Cheats", &rendered)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string()))?;
        crate::save_file::write_atomic(path, rendered.as_bytes())
    }
}

/// Strip a trailing comment starting with `#`, `//`, `;`, or `--`, matching
/// `fn64_abi::memory_rules::gameshark::strip_comment`.
fn strip_gs_comment(raw_line: &str) -> &str {
    let bytes = raw_line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'#' | b';' => return &raw_line[..i],
            b'/' if bytes.get(i + 1) == Some(&b'/') => return &raw_line[..i],
            b'-' if bytes.get(i + 1) == Some(&b'-') => return &raw_line[..i],
            _ => i += 1,
        }
    }
    raw_line
}

fn next_unnamed_label(existing: &[CheatEntry], pending: &[(CheatEntry, bool)]) -> String {
    let mut n = 1usize;
    loop {
        let candidate = format!("Code {n}");
        let taken = existing
            .iter()
            .chain(pending.iter().map(|(entry, _)| entry))
            .any(|entry| entry.label.eq_ignore_ascii_case(&candidate));
        if !taken {
            return candidate;
        }
        n += 1;
    }
}

fn normalize_gameshark_pair_line(line: &str) -> Option<String> {
    let mut parts = line.split_whitespace();
    let a = parts.next()?;
    let b = parts.next()?;
    if parts.next().is_none()
        && a.len() == 8
        && a.bytes().all(|c| c.is_ascii_hexdigit())
        && b.len() == 4
        && b.bytes().all(|c| c.is_ascii_hexdigit())
    {
        Some(format!("{a} {b}"))
    } else {
        None
    }
}

/// Snapshot enabled sections once for the host's lobby. Validate the input
/// before normalizing it: the editor skips malformed lines when importing.
pub fn host_cheats(path: &Path) -> Result<fn64_net::room::HostSyncedCheats, String> {
    use fn64_net::room::{Hex, HostSyncedCheats};
    const EMPTY: &str = "No enabled cheats saved for this game.";
    if !path.is_file() {
        return Err(EMPTY.into());
    }
    let raw = read_memory_rules_bytes(path).map_err(|e| e.to_string())?;
    let text = std::str::from_utf8(&raw).map_err(|e| e.to_string())?;
    for line in text.lines() {
        let line = strip_gs_comment(line).trim();
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            HostSyncedCheats::validate_label(name)?;
        }
    }
    let parsed =
        parse_gameshark_rules("host-synced", "Host Cheats", text).map_err(|e| e.to_string())?;
    let digest = parsed.active_simulation_rules_digest().ok_or(EMPTY)?;
    let sheet = GameSharkCheatSheet::parse_sheet(text);
    let mut source = String::new();
    for entry in sheet.entries.iter().filter(|entry| entry.enabled) {
        source.push_str(&format!("[{}]\n", entry.label));
        for line in &entry.lines {
            source.push_str(&line.to_ascii_uppercase());
            source.push('\n');
        }
    }
    let cheats = HostSyncedCheats::new(source, Hex(digest))?;
    verify_host_cheats(&cheats)?;
    Ok(cheats)
}

pub fn verify_host_cheats(cheats: &fn64_net::room::HostSyncedCheats) -> Result<(), String> {
    let group = parse_gameshark_rules("host-synced", "Host Cheats", cheats.source())
        .map_err(|e| e.to_string())?;
    if group.active_simulation_rules_digest() != Some(cheats.digest().0) {
        return Err("Host cheats do not match the agreed rules digest.".into());
    }
    Ok(())
}

/// Load a per-ROM offline cheats `.gs` file when it exists and contains at
/// least one enabled rule. Returns `Ok(None)` when absent or all entries are
/// toggled off.
pub fn load_active_offline_cheats(
    path: &Path,
) -> Result<Option<MemoryRuleGroup>, MemoryRulesFileError> {
    if !path.is_file() {
        return Ok(None);
    }
    let group = load_memory_rules_file(path)?;
    if group.rules().is_empty() {
        Ok(None)
    } else {
        Ok(Some(group))
    }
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
        std::fs::write(&bad_path, "80100000 0001\nF0100004 0002\n").unwrap();
        let err = load_memory_rules_file(&bad_path).unwrap_err();
        assert!(matches!(
            err,
            MemoryRulesFileError::Validation {
                source: MemoryRuleError::UnsupportedOpcode { opcode: 0xF0, .. },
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

    #[test]
    fn gameshark_cheat_sheet_persists_toggles_and_fails_closed_on_invalid_opcodes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("offline.gs");

        let mut sheet = GameSharkCheatSheet::load_from_file(&path).unwrap();
        assert!(sheet.entries.is_empty());

        // Reject unsupported opcode before mutating the sheet.
        let err = sheet.add_block("[Bad]\nF0100000 0001\n").unwrap_err();
        assert!(matches!(err, MemoryRuleError::UnsupportedOpcode { opcode: 0xF0, .. }));
        assert!(sheet.entries.is_empty());

        // Add two labeled blocks and persist.
        let added = sheet
            .add_block("[Infinite Lives]\n80100000 0063\n\n[High Score]\n81100010 270F\n")
            .expect("valid GameShark blocks");
        assert_eq!(added, 2);
        sheet.save_to_file(&path).unwrap();

        let active = load_active_offline_cheats(&path)
            .expect("load active offline cheats")
            .expect("both enabled");
        assert_eq!(active.rules().len(), 2);

        // Toggle off one entry: file comments out that block and keeps the other active.
        assert!(sheet.set_enabled("Infinite Lives", false).unwrap());
        sheet.save_to_file(&path).unwrap();
        let reloaded = GameSharkCheatSheet::load_from_file(&path).unwrap();
        assert_eq!(reloaded.entries.len(), 2);
        assert!(!reloaded.entries[0].enabled);
        assert!(reloaded.entries[1].enabled);
        let active_one = load_active_offline_cheats(&path)
            .expect("load after toggle")
            .expect("one rule still enabled");
        assert_eq!(active_one.rules().len(), 1);

        // Toggle off remaining rule: load_active_offline_cheats returns Ok(None).
        assert!(sheet.set_enabled("High Score", false).unwrap());
        sheet.save_to_file(&path).unwrap();
        assert!(load_active_offline_cheats(&path).unwrap().is_none());

        // Clearing removes the file cleanly.
        sheet.clear();
        sheet.save_to_file(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn unlabeled_gameshark_pastes_append_as_code_1_code_2_without_overwriting() {
        let mut sheet = GameSharkCheatSheet::default();
        assert_eq!(sheet.add_block("80100000 0001\n").unwrap(), 1);
        assert_eq!(sheet.add_block("80100004 0002\n").unwrap(), 1);
        assert_eq!(sheet.entries.len(), 2);
        assert_eq!(sheet.entries[0].label, "Code 1");
        assert_eq!(sheet.entries[0].lines, vec!["80100000 0001"]);
        assert_eq!(sheet.entries[1].label, "Code 2");
        assert_eq!(sheet.entries[1].lines, vec!["80100004 0002"]);

        // Explicit label still updates its own matching label without touching Code 1/Code 2.
        assert_eq!(sheet.add_block("[Custom]\n80100008 0003\n").unwrap(), 1);
        assert_eq!(sheet.add_block("[custom]\n80100008 0009\n").unwrap(), 1);
        assert_eq!(sheet.entries.len(), 3);
        assert_eq!(sheet.entries[2].lines, vec!["80100008 0009"]);
    }

    #[test]
    fn gameshark_sheet_strips_inline_comments_identically_to_abi_validator() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inline-comments.gs");
        let mut sheet = GameSharkCheatSheet::default();
        let source = "\
[Comments] // header note\n\
80100000 0063 # lives\n\
81100010 270F // score\n\
A0100020 00FF ; uncached\n\
A1100030 1234 -- trailing\n";
        assert_eq!(sheet.add_block(source).unwrap(), 1);
        assert_eq!(
            sheet.entries[0].lines,
            vec![
                "80100000 0063",
                "81100010 270F",
                "A0100020 00FF",
                "A1100030 1234",
            ]
        );
        sheet.save_to_file(&path).unwrap();
        let direct = parse_gameshark_rules("direct", "Direct", source).unwrap();
        let reloaded = load_active_offline_cheats(&path).unwrap().unwrap();
        assert_eq!(reloaded.rules().len(), direct.rules().len());
        assert_eq!(
            reloaded.active_simulation_rules_digest(),
            direct.active_simulation_rules_digest()
        );
    }

    #[test]
    fn invalid_disabled_gameshark_rule_cannot_be_re_enabled_or_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.gs");
        // Simulate a hand-edited disabled entry with an unsupported opcode (0xF0).
        std::fs::write(&path, "# [disabled] [Bad]\n# F0100000 0001\n").unwrap();
        let mut sheet = GameSharkCheatSheet::load_from_file(&path).unwrap();
        assert_eq!(sheet.entries.len(), 1);
        assert!(!sheet.entries[0].enabled);

        let err = sheet.set_enabled("Bad", true).unwrap_err();
        assert!(matches!(err, MemoryRuleError::UnsupportedOpcode { opcode: 0xF0, .. }));
        assert!(!sheet.entries[0].enabled, "failed enable must not mutate state");

        // Even if an invalid entry is forced enabled in memory, save_to_file refuses it.
        sheet.entries[0].enabled = true;
        let save_err = sheet.save_to_file(&path).unwrap_err();
        assert_eq!(save_err.kind(), std::io::ErrorKind::InvalidData);
    }
}

#[test]
fn online_cheats_snapshot_shares_only_enabled_codes_and_verifies_guest_digest() {
    use fn64_abi::memory_rules as abi;
    use fn64_net::room::{Hex, HostSyncedCheats};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("saved.gs");
    assert!(host_cheats(&file).is_err());
    std::fs::write(&file, "[Boost]\n80100000 00ab # private\n# [disabled] [Hidden]\n# 88100000 0001\n[Extra time]\n81100002 1234\n").unwrap();
    let host = host_cheats(&file).unwrap();
    assert_eq!(host.labels(), ["Boost", "Extra time"]);
    assert_eq!(
        host.source(),
        "[Boost]\n80100000 00AB\n[Extra time]\n81100002 1234\n"
    );
    let guest = serde_json::from_slice(&serde_json::to_vec(&host).unwrap()).unwrap();
    for cheats in [&host, &guest] {
        verify_host_cheats(cheats).unwrap();
        abi::install_synced_netplay_rule_group(cheats.source(), cheats.digest().0).unwrap();
        assert_eq!(abi::active_simulation_rules_digest(), Some(host.digest().0));
        abi::set_netplay_session_active(false).unwrap();
    }
    let altered = HostSyncedCheats::new(host.source().to_owned(), Hex([0; 32])).unwrap();
    assert!(verify_host_cheats(&altered).is_err());
    for code in ["88100000 0001", "89100000 0002", "invalid", "# disabled"] {
        std::fs::write(&file, format!("[Boost]\n{code}\n")).unwrap();
        assert!(host_cheats(&file).is_err());
    }
}
