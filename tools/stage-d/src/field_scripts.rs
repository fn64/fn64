//! `--field-scripts`: one fixed input script per ROM, played instead of the generic player.
//!
//! The script is a [`FieldScript`]. That form has no game, version or clock, so a private table
//! supplies them, keyed by normalized ROM SHA-256. Everything is checked before the output
//! directory exists. Per-ROM data here is controller input only.

use crate::driver::{Hold, PadState, Reason};
use crate::save_manifest::{sha256_hex, Object};
use fn64_boot_harness::field_replay::FieldScript;
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};

pub const SCHEMA: &str = "fn64.field-scripts.v1";
/// Row N is held during field N as Stage D counts them, which is not how K10 and shell field
/// replay count: those fold the pumps before the guest starts VI into field 0.
pub const FIELD_CLOCK: &str = "stage-d";
/// The probe did not play the script. `stage_d.py` never scores such a run.
pub const HARNESS_FAILURE_EXIT: i32 = 8;
/// Bounds a table or a script file before it is read.
pub const MAX_FILE_BYTES: u64 = 1 << 20;
/// Ten minutes of 60-field seconds.
pub const MAX_FIELDS: u64 = 36_000;

#[derive(Debug, PartialEq, Eq)]
pub enum Rejection {
    Unreadable(String),
    NotAFile(PathBuf),
    TooLarge(PathBuf),
    Malformed(String),
    UnknownSchema(String),
    /// A key or script digest that is not a lowercase SHA-256.
    Digest(String),
    FieldClock(String),
    RelativePath(PathBuf),
    Length(u64),
    Rom(String),
    NoScript { rom: String },
    ScriptDigest { found: String },
    RowCount { declared: u64, found: u64 },
    RunLength { run: u64, script: u64 },
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(e) => write!(f, "unreadable: {e}"),
            Self::NotAFile(path) => write!(f, "{} is not a regular file", path.display()),
            Self::TooLarge(path) => write!(f, "{} is over {MAX_FILE_BYTES} bytes", path.display()),
            Self::Malformed(e) => write!(f, "malformed: {e}"),
            Self::UnknownSchema(s) => write!(f, "unknown schema {s:?}, expected {SCHEMA:?}"),
            Self::Digest(d) => write!(f, "{d:?} is not a lowercase SHA-256"),
            Self::FieldClock(c) => write!(f, "field clock {c:?}, expected {FIELD_CLOCK:?}"),
            Self::RelativePath(path) => write!(f, "script path {} is not absolute", path.display()),
            Self::Length(n) => write!(f, "{n} fields is outside 1..={MAX_FIELDS}"),
            Self::Rom(e) => write!(f, "ROM: {e}"),
            Self::NoScript { rom } => write!(f, "the table has no script for ROM {}", &rom[..12]),
            Self::ScriptDigest { found } => write!(f, "the script's SHA-256 is {found}, not the table's"),
            Self::RowCount { declared, found } => write!(f, "the table says {declared} fields, the script has {found}"),
            Self::RunLength { run, script } => write!(f, "a run of {run} fields cannot use a script of {script}"),
        }
    }
}

#[derive(Deserialize)]
struct SchemaProbe {
    schema: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    #[serde(rename = "schema")]
    _schema: String,
    #[serde(deserialize_with = "unique_keys")]
    scripts: BTreeMap<String, Object<Entry>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    field_clock: String,
    path: PathBuf,
    sha256: String,
    fields: u64,
}

/// A derived map keeps the last of two equal keys, which would pick one of two scripts silently.
fn unique_keys<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, Object<Entry>>, D::Error> {
    struct Unique;
    impl<'de> Visitor<'de> for Unique {
        type Value = BTreeMap<String, Object<Entry>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object keyed by ROM SHA-256")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut scripts = BTreeMap::new();
            while let Some((rom, entry)) = map.next_entry()? {
                if scripts.insert(rom, entry).is_some() {
                    return Err(A::Error::custom("repeated ROM"));
                }
            }
            Ok(scripts)
        }
    }
    d.deserialize_map(Unique)
}

fn check_digest(digest: &str) -> Result<(), Rejection> {
    let hex = digest.len() == 64 && digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    hex.then_some(()).ok_or_else(|| Rejection::Digest(digest.to_string()))
}

struct Table {
    sha256: String,
    scripts: BTreeMap<String, Object<Entry>>,
}

impl Table {
    fn parse(bytes: &[u8]) -> Result<Self, Rejection> {
        let malformed = |e: serde_json::Error| Rejection::Malformed(e.to_string());
        // The version decides which fields are known, so it is read first.
        let probe: SchemaProbe = serde_json::from_slice(bytes).map_err(malformed)?;
        if probe.schema != SCHEMA {
            return Err(Rejection::UnknownSchema(probe.schema));
        }
        let document: Document = serde_json::from_slice(bytes).map_err(malformed)?;
        for (rom, Object(entry)) in &document.scripts {
            check_digest(rom)?;
            check_digest(&entry.sha256)?;
            if entry.field_clock != FIELD_CLOCK {
                return Err(Rejection::FieldClock(entry.field_clock.clone()));
            }
            if !entry.path.is_absolute() {
                return Err(Rejection::RelativePath(entry.path.clone()));
            }
            if !(1..=MAX_FIELDS).contains(&entry.fields) {
                return Err(Rejection::Length(entry.fields));
            }
        }
        Ok(Self { sha256: sha256_hex(bytes), scripts: document.scripts })
    }
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, Rejection> {
    let unreadable = |e: std::io::Error| Rejection::Unreadable(format!("{}: {e}", path.display()));
    // Opening a FIFO would block, so the type is checked first.
    if !std::fs::metadata(path).map_err(unreadable)?.is_file() {
        return Err(Rejection::NotAFile(path.to_path_buf()));
    }
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let len = file.metadata().map_err(unreadable)?.len();
    read_at_most(file, len).map_err(unreadable)?.ok_or_else(|| Rejection::TooLarge(path.to_path_buf()))
}

/// `None` when over the limit: by `len`, before anything is read, or by a file that then grew.
fn read_at_most(reader: impl std::io::Read, len: u64) -> std::io::Result<Option<Vec<u8>>> {
    if len > MAX_FILE_BYTES {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    reader.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= MAX_FILE_BYTES).then_some(bytes))
}

/// What the run played: `run.json`'s `field_script`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Binding {
    table_sha256: String,
    script_sha256: String,
    /// SHA-256 of the normalized ROM, the table's key.
    input_digest: String,
    field_clock: &'static str,
    fields: u64,
}

impl Binding {
    pub fn script_sha256(&self) -> &str {
        &self.script_sha256
    }

    pub fn is_for(&self, rom_sha256: &str) -> bool {
        self.input_digest == rom_sha256
    }
}

/// Resolve `rom`'s script for a run of `run_fields`. Reads files only. The driven run must use
/// the whole script; the shorter muted runs use its opening rows.
pub fn bind(
    table: &Path,
    rom: &Path,
    run_fields: u64,
    mute_from: Option<u64>,
) -> Result<(Binding, Player), Rejection> {
    let table = Table::parse(&read_bounded(table)?)?;
    let raw = std::fs::read(rom).map_err(|e| Rejection::Unreadable(format!("{}: {e}", rom.display())))?;
    let rom = fn64_discover_core::rom::normalize(&raw).map_err(|e| Rejection::Rom(format!("{e:?}")))?;
    let rom = sha256_hex(&rom.bytes);
    let Some(Object(entry)) = table.scripts.get(&rom) else { return Err(Rejection::NoScript { rom }) };
    let script =
        FieldScript::parse(&read_bounded(&entry.path)?).map_err(|e| Rejection::Malformed(format!("script: {e}")))?;
    if script.sha256() != entry.sha256 {
        return Err(Rejection::ScriptDigest { found: script.sha256().to_string() });
    }
    if script.fields() != entry.fields {
        return Err(Rejection::RowCount { declared: entry.fields, found: script.fields() });
    }
    let fits = if mute_from.is_none() { run_fields == entry.fields } else { run_fields <= entry.fields };
    if !fits {
        return Err(Rejection::RunLength { run: run_fields, script: entry.fields });
    }
    let binding = Binding {
        table_sha256: table.sha256,
        script_sha256: entry.sha256.clone(),
        input_digest: rom,
        field_clock: FIELD_CLOCK,
        fields: entry.fields,
    };
    Ok((binding, Player { script, mute_from, held_until: 0 }))
}

/// One pump covered several fields and the script asked for another pad in one of them.
#[derive(Debug, PartialEq, Eq)]
pub struct SkippedInput {
    field: u64,
    skipped: u64,
}

impl fmt::Display for SkippedInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "one pump from field {} ran past field {}, whose scripted pad differs", self.field, self.skipped)
    }
}

/// Plays row N at field N. It sees nothing of the guest.
pub struct Player {
    script: FieldScript,
    mute_from: Option<u64>,
    held_until: u64,
}

impl Player {
    fn row(&self, field: u64) -> PadState {
        let input = self.script.input(field).expect("bind covers every field of the run");
        PadState { buttons: input.button, stick_x: input.stick_x, stick_y: input.stick_y }
    }

    /// The pad for `field`, plus the hold (a run of equal rows) that begins here. Like the generic
    /// player's, it is the decision before muting.
    pub fn pad_for(&mut self, field: u64) -> (PadState, Option<Hold>) {
        let pad = self.row(field);
        if field < self.held_until {
            return (pad, None);
        }
        let end = (field + 1..self.script.fields()).find(|&f| self.row(f) != pad).unwrap_or(self.script.fields());
        self.held_until = end;
        let hold = Hold { from_field: field, to_field: end, pad, reason: Reason::Script };
        (pad, (pad != PadState::NEUTRAL).then_some(hold))
    }

    /// Did a pump that began at `field` and covered `delta` fields run past a row the guest
    /// should have seen? Muted rows are all neutral.
    pub fn skipped_input(&self, field: u64, delta: u64) -> Option<SkippedInput> {
        let delivered = |f| if self.mute_from.is_some_and(|m| f >= m) { PadState::NEUTRAL } else { self.row(f) };
        let held = delivered(field);
        (field + 1..field + delta).find(|&f| delivered(f) != held).map(|skipped| SkippedInput { field, skipped })
    }
}

#[cfg(test)]
mod tests;
