//! Opt-in diagnostic census shared by fn64 probes: one arm gate, one record.
//!
//! Probes call [`arm`] before boot and write [`snapshot_json`] next to their
//! run record, through a [`CensusFile`] when a panic hook also writes it.
//! Unarmed, every recording call is one relaxed atomic load and returns.
//! Recording never changes the caller's control flow or values: a call site
//! that would trap, return an error, or substitute a default still does
//! exactly that. Kinds:
//!
//! - [`timing`]: per-emulated-second event rates checked against
//!   `docs/timing-invariants.toml` (`docs/TIMING-FIDELITY.md`).
//! - keyed counters, the record's `entries`: which paths fn64 does not model
//!   each ROM reaches, keyed by [`Kind`], a stable id, an optional detail (up
//!   to four words or a normalized message) and a [`Tag`]
//!   (`docs/UNMODELED-CENSUS.md`). They are process-global, so the render
//!   worker and the guest thread feed one table.
//! - [`exception`]: exception-vector writes and exception storms, each behind
//!   its own switch.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

pub mod exception;
mod output;
pub mod timing;

pub use output::CensusFile;

pub const SCHEMA: &str = "fn64.diag-census.v1";

static ARMED: AtomicBool = AtomicBool::new(false);
static TABLE: Mutex<BTreeMap<Key, u64>> = Mutex::new(BTreeMap::new());
// Per counter address: the value and device time of its previous read.
static COUNTER_LAST: Mutex<BTreeMap<u32, (u32, u64)>> = Mutex::new(BTreeMap::new());

/// What a counter measures. The census ranks ids within a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A fail-closed stop: a trap, an unsupported event, or a panic whose
    /// message was normalized into an id.
    Refusal,
    /// A guest device access that fn64 serves from a default, a shadow
    /// register, or open bus rather than a modeled device.
    Unmodeled,
    /// A read of state with no defined value: a TMEM byte that no load
    /// wrote, or whose last load left it undefined.
    NeverWritten,
    /// A distinct renderer configuration a draw used.
    RenderMode,
    /// A libultra entry point reached through a host shim.
    OsCall,
    /// An executor message delivery or delivery registration, keyed by
    /// source, outcome and queue. Activity, not a defect.
    Message,
    /// A synchronous CPU exception entered into guest state (Cause.ExcCode
    /// and EPC). A guest that handles its own fault leaves no other trace.
    GuestException,
    /// A guest read of a register hardware advances on its own, tagged by
    /// whether it moved since the previous read ([`counter_read`]).
    CounterRead,
}

impl Kind {
    pub const ALL: [Kind; 8] = [
        Kind::Refusal,
        Kind::Unmodeled,
        Kind::NeverWritten,
        Kind::RenderMode,
        Kind::OsCall,
        Kind::Message,
        Kind::GuestException,
        Kind::CounterRead,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Kind::Refusal => "refusal",
            Kind::Unmodeled => "unmodeled",
            Kind::NeverWritten => "never_written",
            Kind::RenderMode => "render_mode",
            Kind::OsCall => "os_call",
            Kind::Message => "message",
            Kind::GuestException => "guest_exception",
            Kind::CounterRead => "counter_read",
        }
    }
}

/// Planner verdict on a counted configuration, or how a counter read
/// compares with the previous one. Only render modes and counter reads carry
/// anything other than [`Tag::Hit`]. Admission is a planning verdict, not a
/// fidelity claim: an admitted draw can still fail later in execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tag {
    /// Counted with no verdict.
    Hit,
    /// The draw's plan was admitted.
    Admitted,
    /// The draw's plan was refused; this draw's error stopped the decode.
    Refused,
    /// The counter read a different value than its previous read.
    Advanced,
    /// The counter read the same value as its previous read, though device
    /// time moved in between.
    Stale,
}

impl Tag {
    pub const fn as_str(self) -> &'static str {
        match self {
            Tag::Hit => "hit",
            Tag::Admitted => "admitted",
            Tag::Refused => "refused",
            Tag::Advanced => "advanced",
            Tag::Stale => "stale",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Words {
    len: u8,
    words: [u64; 4],
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Detail {
    None,
    Words(Words),
    Text(Box<str>),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Key {
    kind: Kind,
    id: &'static str,
    detail: Detail,
    tag: Tag,
}

/// One row of [`snapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    /// `id`, then `:` and the detail when there is one. Words render as
    /// fixed-width lowercase hex so the id is stable across runs.
    pub id: String,
    pub tag: Tag,
    pub count: u64,
}

#[inline(always)]
pub fn armed() -> bool {
    ARMED.load(Ordering::Relaxed)
}

/// Arm every census kind. Idempotent; never clears what was counted.
pub fn arm() {
    ARMED.store(true, Ordering::Relaxed);
}

/// Stop recording; what was counted stays readable.
pub fn disarm() {
    ARMED.store(false, Ordering::Relaxed);
}

/// Disarm, then drop everything every kind has counted and every redaction.
pub fn reset() {
    disarm();
    table().clear();
    COUNTER_LAST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    REDACTIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    exception::reset();
    timing::reset_for_session();
}

/// Count one hit of a static id.
#[inline]
pub fn hit(kind: Kind, id: &'static str) {
    if armed() {
        record(kind, id, Detail::None, Tag::Hit);
    }
}

/// Count one hit of `id` refined by up to four words (register address,
/// mode words). Extra words beyond four are a caller bug and panic.
#[inline]
pub fn hit_words(kind: Kind, id: &'static str, words: &[u64]) {
    if armed() {
        let detail = if words.is_empty() {
            Detail::None
        } else {
            Detail::Words(pack(words))
        };
        record(kind, id, detail, Tag::Hit);
    }
}

/// Count one hit of `id` refined by text that is only built when armed.
#[inline]
pub fn hit_with(kind: Kind, id: &'static str, detail: impl FnOnce() -> String) {
    if armed() {
        record(kind, id, Detail::Text(detail().into_boxed_str()), Tag::Hit);
    }
}

/// Count one draw under the configuration `words`, tagged with the verdict
/// of that draw's own plan.
#[inline]
pub fn render_mode(id: &'static str, words: &[u64], admitted: bool) {
    if armed() {
        let tag = if admitted { Tag::Admitted } else { Tag::Refused };
        record(Kind::RenderMode, id, Detail::Words(pack(words)), tag);
    }
}

/// Count a refusal whose id is the normalized form of its message.
#[inline]
pub fn refusal(id: &'static str, message: &str) {
    if armed() {
        let detail = normalize_message(message);
        record(
            Kind::Refusal,
            id,
            Detail::Text(detail.into_boxed_str()),
            Tag::Hit,
        );
    }
}

/// Count one guest read of the register at physical address `physical`,
/// which hardware advances on its own, as `counter.read:<physical>`. The tag
/// compares it with the previous read of that register: [`Tag::Advanced`]
/// when the value differs, [`Tag::Stale`] when it is the same although
/// device time (`now`, master cycles) moved, and [`Tag::Hit`] for a first
/// read or one at the same device time. A register that only ever reads
/// stale is frozen where hardware would have moved it. The previous reads
/// live here, so the device model's own state never changes.
pub fn counter_read(physical: u32, value: u32, now: u64) {
    if !armed() {
        return;
    }
    let previous = COUNTER_LAST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(physical, (value, now));
    let tag = match previous {
        Some((last, _)) if last != value => Tag::Advanced,
        Some((_, at)) if at != now => Tag::Stale,
        _ => Tag::Hit,
    };
    record(
        Kind::CounterRead,
        "counter.read",
        Detail::Words(pack(&[u64::from(physical)])),
        tag,
    );
}

/// Distinct EPCs kept per exception code; later EPCs count under
/// `exc.epc_other:<code>`, so a guest that faults everywhere adds a bounded
/// number of keys.
pub const MAX_EXCEPTION_EPCS: usize = 8;

/// Count one guest exception: `exc:<code>` always, plus `exc.epc:<code>:<epc>`
/// for the first [`MAX_EXCEPTION_EPCS`] distinct EPCs of that code. When an
/// EPC is first admitted, one sample records who faulted and on what address:
/// `exc.first:<code>:<epc>:<thread>[:<badvaddr>]`, or `exc.first.host` with
/// no thread word when no guest thread was active. `epc` is the fault's
/// reported EPC: the faulting instruction, or the branch before it for a
/// delay-slot fault, even when EXL was already set and the CPU left CP0 EPC
/// unchanged. `thread` is only called when armed. Returns whether this call
/// admitted the EPC, so the caller can sample more about its first fault.
pub fn guest_exception(
    code: u32,
    epc: u32,
    bad_vaddr: Option<u64>,
    thread: impl FnOnce() -> Option<u32>,
) -> bool {
    if !armed() {
        return false;
    }
    let thread = thread();
    let code = u64::from(code);
    let epc = u64::from(epc);
    let key = |id, words: &[u64]| Key {
        kind: Kind::GuestException,
        id,
        detail: Detail::Words(pack(words)),
        tag: Tag::Hit,
    };
    let total = key("exc", &[code]);
    let site = key("exc.epc", &[code, epc]);
    let low = key("exc.epc", &[code, 0]);
    let high = key("exc.epc", &[code, u64::from(u32::MAX)]);
    let other = key("exc.epc_other", &[code]);
    let mut sample = Vec::with_capacity(4);
    sample.extend([code, epc]);
    sample.extend(thread.map(u64::from));
    sample.extend(bad_vaddr);
    let first = key(
        if thread.is_some() {
            "exc.first"
        } else {
            "exc.first.host"
        },
        &sample,
    );
    let mut table = table();
    let count = table.entry(total).or_insert(0);
    *count = count.saturating_add(1);
    let mut admitted = false;
    let site = if table.contains_key(&site) {
        site
    } else if table.range(low..=high).count() < MAX_EXCEPTION_EPCS {
        table.insert(first, 1);
        admitted = true;
        site
    } else {
        other
    };
    let count = table.entry(site).or_insert(0);
    *count = count.saturating_add(1);
    admitted
}

// Nothing that can panic runs while TABLE is held: callers build detail text
// before calling, and the count saturates. So a panic hook that records on
// the panicking thread never finds the table held by that same thread.
#[cold]
#[inline(never)]
fn record(kind: Kind, id: &'static str, detail: Detail, tag: Tag) {
    let key = Key {
        kind,
        id,
        detail,
        tag,
    };
    let mut table = table();
    let count = table.entry(key).or_insert(0);
    *count = count.saturating_add(1);
}

fn pack(words: &[u64]) -> Words {
    assert!(
        words.len() <= 4,
        "fn64-diag: at most four detail words, got {}",
        words.len()
    );
    let mut packed = [0u64; 4];
    packed[..words.len()].copy_from_slice(words);
    Words {
        len: words.len() as u8,
        words: packed,
    }
}

// A panic while the table is held must not hide the census of the run that
// panicked; the table holds only counts, so a poisoned guard is still whole.
fn table() -> MutexGuard<'static, BTreeMap<Key, u64>> {
    TABLE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Every count, ordered by kind, then id.
pub fn snapshot() -> Vec<Entry> {
    table()
        .iter()
        .map(|(key, count)| Entry {
            kind: key.kind,
            id: render_id(key.id, &key.detail),
            tag: key.tag,
            count: *count,
        })
        .collect()
}

fn render_id(id: &str, detail: &Detail) -> String {
    match detail {
        Detail::None => id.to_owned(),
        Detail::Text(text) => format!("{id}:{text}"),
        Detail::Words(words) => {
            let mut out = String::from(id);
            for word in &words.words[..usize::from(words.len)] {
                if *word <= u64::from(u32::MAX) {
                    let _ = write!(out, ":{word:08x}");
                } else {
                    let _ = write!(out, ":{word:016x}");
                }
            }
            out
        }
    }
}

/// The whole census as one JSON document (`fn64.diag-census.v1`). A timing
/// state locked by the calling thread (a panic hook firing mid-update) is
/// written as `null` instead of deadlocking.
pub fn snapshot_json() -> String {
    let timing = timing::report_json().unwrap_or_else(|| "null".to_string());
    let mut out = String::new();
    let _ = write!(
        out,
        "{{\"schema\":\"{SCHEMA}\",\"armed\":{},\"entries\":[",
        armed()
    );
    for (index, entry) in snapshot().iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("{\"kind\":\"");
        out.push_str(entry.kind.as_str());
        out.push_str("\",\"id\":");
        push_json_string(&mut out, &entry.id);
        out.push_str(",\"tag\":\"");
        out.push_str(entry.tag.as_str());
        let _ = write!(out, "\",\"count\":{}}}", entry.count);
    }
    let _ = write!(out, "],\"timing\":{timing}");
    if let Some(section) = exception::section_json() {
        let _ = write!(out, ",\"exception_forensics\":{section}");
    }
    out.push('}');
    out
}

fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

// Production renderer errors carry ~150 characters of stream location
// before the reason that tells one refusal class from another.
const MAX_MESSAGE_CHARS: usize = 400;

// A number right after one of these words names what failed (which
// register, which opcode), so it stays in the id instead of becoming `N`.
const SEMANTIC_NUMBER_WORDS: [&str; 5] = ["register", "reg", "opcode", "cop", "channel"];
// After `command` a `0x` value is the command itself (a FlashRAM command
// word) but a decimal is a stream position, so only the hex form is kept.
const SEMANTIC_HEX_WORDS: [&str; 2] = ["command", "cmd"];

static REDACTIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Replace every occurrence of `literal` (e.g. the ROM path a probe was
/// given) with `<rom>` in ids built by [`normalize_message`], so a title or
/// machine path never reaches the census even when it contains spaces.
pub fn redact(literal: &str) {
    if !literal.is_empty() {
        REDACTIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(literal.to_owned());
    }
}

/// Reduce a refusal message to a stable id: the first line, with counts,
/// addresses, hex digests and file paths replaced by placeholders and
/// whitespace collapsed. Two ROMs that stop at the same refusal with
/// different addresses or counts share one id; a number naming a register,
/// opcode, coprocessor or channel is kept.
pub fn normalize_message(message: &str) -> String {
    let mut line = message.lines().next().unwrap_or("").to_owned();
    for literal in REDACTIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
    {
        line = line.replace(literal.as_str(), "<rom>");
    }
    let mut out = String::with_capacity(line.len().min(MAX_MESSAGE_CHARS));
    let chars: Vec<char> = line.chars().collect();
    let mut index = 0;
    let mut last_space = true;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
            index += 1;
            continue;
        }
        last_space = false;
        let prev_is_word = index > 0 && is_word(chars[index - 1]);
        if !prev_is_word {
            if let Some(end) = quoted_path_end(&chars, index) {
                out.push_str("\"<path>\"");
                index = end;
                continue;
            }
            if let Some(end) = path_end(&chars, index) {
                let token: String = chars[index..end].iter().collect();
                out.push_str(&path_placeholder(&token));
                index = end;
                continue;
            }
            if let Some((end, placeholder)) = number_end(&chars, index) {
                let semantic = follows_word_in(&out, &SEMANTIC_NUMBER_WORDS)
                    || (placeholder == "0x#" && follows_word_in(&out, &SEMANTIC_HEX_WORDS));
                if semantic {
                    out.extend(&chars[index..end]);
                } else {
                    out.push_str(placeholder);
                }
                index = end;
                continue;
            }
        }
        out.push(ch);
        index += 1;
    }
    let trimmed = out.trim_end();
    match trimmed.char_indices().nth(MAX_MESSAGE_CHARS) {
        Some((cut, _)) => trimmed[..cut].to_owned(),
        None => trimmed.to_owned(),
    }
}

// A standalone number starting at `index`: `0x`-prefixed hex, a decimal
// (with `_` separators or a fraction), or a bare hex run of eight or more
// digits (an address or digest). A token glued to letters (`2cyc`, `rgba32`)
// is an identifier, not a number.
fn number_end(chars: &[char], index: usize) -> Option<(usize, &'static str)> {
    let ch = chars[index];
    let standalone = |end: usize| !chars.get(end).is_some_and(|c| is_word(*c));
    if ch == '0'
        && matches!(chars.get(index + 1), Some('x' | 'X'))
        && chars.get(index + 2).is_some_and(|c| c.is_ascii_hexdigit())
    {
        let end = scan_while(chars, index + 2, |c| c.is_ascii_hexdigit() || c == '_');
        return standalone(end).then_some((end, "0x#"));
    }
    if ch.is_ascii_digit() {
        let end = scan_while(chars, index, |c| c.is_ascii_digit() || c == '_' || c == '.');
        let end = if chars[end - 1] == '.' { end - 1 } else { end };
        if standalone(end) {
            return Some((end, "N"));
        }
    }
    if ch.is_ascii_hexdigit() {
        let end = scan_while(chars, index, |c| c.is_ascii_hexdigit());
        if end - index >= 8 && standalone(end) {
            return Some((end, "N"));
        }
    }
    None
}

fn follows_word_in(out: &str, words: &[&str]) -> bool {
    let before = out.trim_end();
    let word_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_ascii_alphabetic())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let word = &before[word_start..];
    before.len() < out.len()
        && words
            .iter()
            .any(|semantic| word.eq_ignore_ascii_case(semantic))
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn scan_while(chars: &[char], start: usize, keep: impl Fn(char) -> bool) -> usize {
    let mut end = start;
    while end < chars.len() && keep(chars[end]) {
        end += 1;
    }
    end
}

// A double-quoted string holding a path separator (a `{:?}`-formatted path),
// which may contain spaces and escaped quotes: `"/roms/Some Title (USA).z64"`.
// In `{:?}` output a Windows separator is the escape `\\`; other escapes
// (`\"`, `\n`, ...) are text, not separators.
fn quoted_path_end(chars: &[char], index: usize) -> Option<usize> {
    if chars[index] != '"' {
        return None;
    }
    let mut at = index + 1;
    let mut separator = chars.get(index + 1).is_some_and(char::is_ascii_alphabetic)
        && chars.get(index + 2) == Some(&':')
        && matches!(chars.get(index + 3), Some('\\' | '/'));
    loop {
        match chars.get(at)? {
            '"' => break,
            '\\' => {
                separator |= chars.get(at + 1) == Some(&'\\');
                at += 1;
            }
            '/' => separator = true,
            _ => {}
        }
        at += 1;
    }
    separator.then_some(at + 1)
}

// A file path starting at `index`: rooted (`/`, `~`, `<`) with two or more
// separators, a Windows drive path, or a relative path whose last segment
// has a file extension (`roms/a.z64`).
fn path_end(chars: &[char], index: usize) -> Option<usize> {
    let end = scan_while(chars, index, |c| !c.is_whitespace() && c != ',' && c != ')');
    let token = &chars[index..end];
    let separators = token.iter().filter(|c| matches!(c, '/' | '\\')).count();
    if separators == 0 {
        return None;
    }
    let rooted = matches!(token[0], '/' | '~' | '<') && separators >= 2;
    let drive = token.len() >= 3
        && token[0].is_ascii_alphabetic()
        && token[1] == ':'
        && matches!(token[2], '/' | '\\');
    let last = token
        .iter()
        .rposition(|c| matches!(c, '/' | '\\'))
        .map_or(token, |at| &token[at + 1..]);
    let has_extension = last
        .iter()
        .position(|c| *c == '.')
        .is_some_and(|dot| dot > 0 && last.get(dot + 1).is_some_and(|c| c.is_ascii_alphabetic()));
    let has_letter = token.iter().any(char::is_ascii_alphabetic);
    (rooted || drive || (has_extension && has_letter)).then_some(end)
}

fn path_placeholder(token: &str) -> String {
    match token.rfind(['/', '\\']) {
        Some(slash) => {
            let tail = &token[slash + 1..];
            let file = tail.split(':').next().unwrap_or(tail);
            if file.ends_with(".rs") {
                format!("<path>/{file}")
            } else {
                "<path>".to_owned()
            }
        }
        None => "<path>".to_owned(),
    }
}

/// The source file of a panic location: repository-relative when it is
/// under `crates/`, `tools/` or `examples/`, `<dep>/file` for Cargo and
/// standard-library sources, `<path>/file` for any other absolute path.
/// Line numbers are dropped so an id survives unrelated edits to the file.
pub fn normalize_location(file: &str) -> String {
    let file = file.replace('\\', "/");
    let name = file.rsplit('/').next().unwrap_or(&file);
    if file.contains("/.cargo/") || file.contains("/rustc/") {
        return format!("<dep>/{name}");
    }
    if let Some(at) = ["crates/", "tools/", "examples/"].iter().find_map(|anchor| {
        file.rmatch_indices(anchor)
            .map(|(at, _)| at)
            .find(|&at| at == 0 || file[..at].ends_with('/'))
    }) {
        return file[at..].to_owned();
    }
    if file.starts_with('/') || file.get(1..3) == Some(":/") {
        format!("<path>/{name}")
    } else {
        file
    }
}

#[cfg(test)]
mod tests;
