//! `--field-scripts`: one fixed input script per ROM, played instead of the generic player.
//!
//! The script is a [`FieldScript`]. That form has no game, version or clock, so a private table
//! supplies them, keyed by normalized ROM SHA-256. Everything is checked before the output
//! directory exists. Per-ROM data here is controller input and what the save devices held only.

use crate::driver::{Hold, PadState, Reason};
use crate::save_manifest::{sha256_hex, Object};
use fn64_boot_harness::field_replay::{FieldScript, TimingStamp};
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};

pub mod start;

pub const SCHEMA: &str = "fn64.field-scripts.v2";
/// It had no timing stamps.
const UNSTAMPED_SCHEMA: &str = "fn64.field-scripts.v1";
/// Row N is held during field N as Stage D counts them, which is not how K10 and shell field
/// replay count: those fold the pumps before the guest starts VI into field 0.
pub const FIELD_CLOCK: &str = "stage-d";
/// The probe did not play the script. `stage_d.py` never scores such a run.
pub const HARNESS_FAILURE_EXIT: i32 = 8;
/// Bounds a table or a script file before it is read.
pub const MAX_FILE_BYTES: u64 = 1 << 20;
/// Fifteen minutes of 60-field seconds: ten of play and five to reach it. The longest rows still fit
/// `MAX_FILE_BYTES`.
pub const MAX_FIELDS: u64 = 54_000;

/// A file as a refusal names it. Paths and file names are private and can hold a game's title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Table,
    /// A `--start` file.
    Start,
    /// The first 12 digits of its ROM's key.
    Script(String),
    Save(String),
    Pak(String),
    Rom,
    Output,
}

impl Source {
    fn script(rom: &str) -> Self {
        Self::Script(rom[..12].to_string())
    }

    fn save(rom: &str) -> Self {
        Self::Save(rom[..12].to_string())
    }

    fn pak(rom: &str) -> Self {
        Self::Pak(rom[..12].to_string())
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Table => f.write_str("table"),
            Self::Start => f.write_str("start"),
            Self::Script(rom) => write!(f, "script {rom}"),
            Self::Save(rom) => write!(f, "starting save {rom}"),
            Self::Pak(rom) => write!(f, "Controller Pak {rom}"),
            Self::Rom => f.write_str("ROM"),
            Self::Output => f.write_str("the run's output directory"),
        }
    }
}

/// These reach `run.json` and the logs, so none quotes a value it refuses: a misplaced one could
/// be a path.
#[derive(Debug, PartialEq, Eq)]
pub enum Rejection {
    Unreadable(Source, ErrorKind),
    NotAFile(Source),
    TooLarge(Source),
    Malformed(Source, String),
    UnknownSchema,
    UnstampedSchema,
    RomKey,
    ScriptDigestForm(Source),
    FieldClock(Source),
    ScriptPath(Source),
    Length(Source, u64),
    StampForm(Source),
    NoStamp(Source),
    /// The parts of the stamp that differ, with the script's value and this build's.
    Stamp(Source, Vec<(String, String, String)>),
    Rom(String),
    NoScript { rom: String },
    ScriptDigest { found: String },
    RowCount { declared: u64, found: u64 },
    RunLength { run: u64, script: u64 },
    Mute { from: u64, run: u64 },
    Start(Source, start::Problem),
    OutputPath,
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(source, kind) => write!(f, "{source} is unreadable: {kind}"),
            Self::NotAFile(source) => write!(f, "{source} is a symlink or not a regular file"),
            Self::TooLarge(source) => write!(f, "{source} is over {MAX_FILE_BYTES} bytes"),
            Self::Malformed(source, e) => write!(f, "{source} is malformed: {e}"),
            Self::UnknownSchema => write!(f, "table: the schema is not {SCHEMA}"),
            Self::UnstampedSchema => {
                write!(f, "table: {UNSTAMPED_SCHEMA} has no timing stamps; make {SCHEMA} from a run of this build")
            }
            Self::RomKey => write!(f, "table: a key is not a lowercase SHA-256"),
            Self::ScriptDigestForm(source) => write!(f, "{source}: sha256 is not a lowercase SHA-256"),
            Self::FieldClock(source) => write!(f, "{source}: the field clock is not {FIELD_CLOCK}"),
            Self::ScriptPath(source) => write!(f, "{source}: the path is not absolute or has a NUL"),
            Self::Length(source, n) => write!(f, "{source}: {n} fields is outside 1..={MAX_FIELDS}"),
            Self::StampForm(source) => write!(f, "{source}: the timing stamp is malformed"),
            Self::NoStamp(source) => write!(f, "{source} has no timing stamp; make it again from a run of this build"),
            Self::Stamp(source, parts) => {
                write!(f, "{source} was made under another timing stamp:")?;
                for (part, script, build) in parts {
                    write!(f, " {part} {script:.12}, not {build:.12};")?;
                }
                f.write_str(" make it again from a run of this build")
            }
            Self::Rom(e) => write!(f, "ROM: {e}"),
            Self::NoScript { rom } => write!(f, "the table has no script for ROM {}", &rom[..12]),
            Self::ScriptDigest { found } => write!(f, "the script's SHA-256 is {found}, not the table's"),
            Self::RowCount { declared, found } => write!(f, "the table says {declared} fields, the script has {found}"),
            Self::RunLength { run, script } => write!(f, "a run of {run} fields cannot use a script of {script}"),
            Self::Start(source, problem) => write!(f, "{source}: {problem}"),
            Self::OutputPath => write!(f, "{} does not exist and its path has a \"..\"", Source::Output),
            Self::Mute { from, run } => write!(f, "muting from field {from} is at or past the last of {run} fields"),
        }
    }
}

/// Where the JSON is wrong. Its own message can quote the value.
fn position(e: &serde_json::Error) -> String {
    format!("{:?} error at line {} column {}", e.classify(), e.line(), e.column())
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
    start: Object<start::Start>,
    /// Of the run the script was made from. Without one it plays only when asked for.
    timing_stamp: Option<Object<TimingStamp>>,
}

/// The stamp's parts, once each is known to be a number, a digest or a plain word: they are quoted
/// in refusals and records.
fn stamp_parts(stamp: &TimingStamp) -> Option<BTreeMap<String, String>> {
    let serde_json::Value::Object(parts) = serde_json::to_value(stamp).expect("a stamp is plain JSON") else {
        return None;
    };
    parts
        .into_iter()
        .map(|(part, value)| {
            let text = value.as_str().map_or_else(|| value.to_string(), str::to_string);
            let hex = |digits| text.len() == digits && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            let plain = match part.as_str() {
                "protocol" => value.is_u64(),
                "timing_revision" => {
                    (1..=32).contains(&text.len()) && text.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
                }
                "policy_digest" => hex(64),
                "raw_file_key" => hex(12),
                _ => false,
            };
            plain.then_some((part, text))
        })
        .collect()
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

fn is_digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

struct Table {
    sha256: String,
    scripts: BTreeMap<String, Object<Entry>>,
}

impl Table {
    fn parse(bytes: &[u8]) -> Result<Self, Rejection> {
        let malformed = |e: serde_json::Error| Rejection::Malformed(Source::Table, position(&e));
        // The version decides which fields are known, so it is read first.
        let probe: SchemaProbe = serde_json::from_slice(bytes).map_err(malformed)?;
        match probe.schema.as_str() {
            SCHEMA => {}
            UNSTAMPED_SCHEMA => return Err(Rejection::UnstampedSchema),
            _ => return Err(Rejection::UnknownSchema),
        }
        let document: Document = serde_json::from_slice(bytes).map_err(malformed)?;
        for (rom, Object(entry)) in &document.scripts {
            if !is_digest(rom) {
                return Err(Rejection::RomKey);
            }
            let script = Source::script(rom);
            if !is_digest(&entry.sha256) {
                return Err(Rejection::ScriptDigestForm(script));
            }
            if entry.field_clock != FIELD_CLOCK {
                return Err(Rejection::FieldClock(script));
            }
            if !entry.path.is_absolute() || entry.path.as_os_str().as_encoded_bytes().contains(&0) {
                return Err(Rejection::ScriptPath(script));
            }
            if !(1..=MAX_FIELDS).contains(&entry.fields) {
                return Err(Rejection::Length(script, entry.fields));
            }
            if entry.timing_stamp.as_ref().is_some_and(|Object(stamp)| stamp_parts(stamp).is_none()) {
                return Err(Rejection::StampForm(script));
            }
            entry.start.0.check(rom)?;
        }
        Ok(Self { sha256: sha256_hex(bytes), scripts: document.scripts })
    }
}

fn read_bounded(path: &Path, source: &Source) -> Result<Vec<u8>, Rejection> {
    let unreadable = |e: std::io::Error| Rejection::Unreadable(source.clone(), e.kind());
    // A symlink is not a file here. Opening a FIFO would block, so the type is checked first.
    if !std::fs::symlink_metadata(path).map_err(unreadable)?.is_file() {
        return Err(Rejection::NotAFile(source.clone()));
    }
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let len = file.metadata().map_err(unreadable)?.len();
    read_at_most(file, len).map_err(unreadable)?.ok_or_else(|| Rejection::TooLarge(source.clone()))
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
    start: start::Record,
    /// The script's, which is the run's own unless `--diag-unchecked-stamp` let it differ.
    timing_stamp: Option<TimingStamp>,
}

impl Binding {
    pub fn script_sha256(&self) -> &str {
        &self.script_sha256
    }

    pub fn is_for(&self, rom_sha256: &str) -> bool {
        self.input_digest == rom_sha256
    }

    /// The same rows are other input under another guest clock, protocol, boot policy or ROM file.
    pub fn check_stamp(&self, run: &TimingStamp) -> Result<(), Rejection> {
        let source = Source::script(&self.input_digest);
        let Some(script) = &self.timing_stamp else { return Err(Rejection::NoStamp(source)) };
        if script == run {
            return Ok(());
        }
        let parts = |stamp| stamp_parts(stamp).expect("checked with the table");
        let differing = parts(script).into_iter().zip(parts(run).into_values());
        let differing = differing.filter(|((_, script), build)| script != build);
        Err(Rejection::Stamp(source, differing.map(|((part, script), build)| (part, script, build)).collect()))
    }
}

/// What the table gives one run of a ROM.
pub struct Bound {
    pub binding: Binding,
    pub player: Player,
    pub start: start::Loaded,
}

/// The SHA-256 of the normalized image, which does not depend on the file's byte order.
fn rom_key(rom: &Path) -> Result<String, Rejection> {
    let raw = std::fs::read(rom).map_err(|e| Rejection::Unreadable(Source::Rom, e.kind()))?;
    let rom = fn64_discover_core::rom::normalize(&raw).map_err(|e| Rejection::Rom(format!("{e:?}")))?;
    Ok(sha256_hex(&rom.bytes))
}

/// What a `--start` file, with nothing but a table's `start` in it, gives a run without a script.
pub fn load_start(path: &Path, rom: &Path, out_dir: &Path) -> Result<start::Loaded, Rejection> {
    let bytes = read_bounded(path, &Source::Start)?;
    let Object(start) = serde_json::from_slice::<Object<start::Start>>(&bytes)
        .map_err(|e| Rejection::Malformed(Source::Start, position(&e)))?;
    let rom = rom_key(rom)?;
    start.check_apart_from(out_dir, &rom)?;
    start.load(&rom)
}

/// Resolve `rom`'s script for a run of `run_fields`. Reads files only. The driven run must use
/// the whole script; the shorter muted runs use its opening rows. All begin with the same save.
/// A run that would write over a starting file of any entry when it writes to `out_dir` is refused.
pub fn bind(
    table: &Path,
    rom: &Path,
    out_dir: &Path,
    run_fields: u64,
    mute_from: Option<u64>,
) -> Result<Bound, Rejection> {
    let table = Table::parse(&read_bounded(table, &Source::Table)?)?;
    let rom = rom_key(rom)?;
    let Some(Object(entry)) = table.scripts.get(&rom) else { return Err(Rejection::NoScript { rom }) };
    let source = Source::script(&rom);
    let script = FieldScript::parse(&read_bounded(&entry.path, &source)?).map_err(|e| {
        let json = e.get_ref().and_then(|e| e.downcast_ref::<serde_json::Error>());
        Rejection::Malformed(source, json.map_or_else(|| "it has no rows".to_string(), position))
    })?;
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
    if let Some(from) = mute_from.filter(|&from| from >= run_fields.saturating_sub(1)) {
        return Err(Rejection::Mute { from, run: run_fields });
    }
    for (rom, Object(entry)) in &table.scripts {
        entry.start.0.check_apart_from(out_dir, rom)?;
    }
    let start = entry.start.0.load(&rom)?;
    let binding = Binding {
        table_sha256: table.sha256,
        script_sha256: entry.sha256.clone(),
        input_digest: rom,
        field_clock: FIELD_CLOCK,
        fields: entry.fields,
        start: start.record.clone(),
        timing_stamp: entry.timing_stamp.as_ref().map(|Object(stamp)| stamp.clone()),
    };
    Ok(Bound { binding, player: Player { script, mute_from, held_until: 0 }, start })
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
