//! Cross-platform bounded rolling runtime error and observability log (`#1393`).
//!
//! Writes single-line UTC-timestamped ASCII records to `<data_dir>/fn64.log`
//! (or `<profile_dir>/fn64.log` under `--profile-dir`), rotating to `fn64.log.1`
//! at 1 MiB. Never panics if uninitialized or if disk I/O fails.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::profile_paths::ProfilePaths;

/// Maximum bytes retained in `fn64.log` before rotating to `fn64.log.1`.
pub const MAX_LOG_BYTES: u64 = 1_048_576;

/// Maximum bytes for any single log line (including the trailing `\n`).
pub const MAX_LINE_BYTES: usize = 2048;

/// Bound raw message length after ASCII normalization before running redaction
/// so pathological inputs cannot trigger excessive work.
const MAX_SANITIZE_INPUT_BYTES: usize = MAX_LINE_BYTES * 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// Derive the persistent runtime log path from [`ProfilePaths`].
///
/// Honors `--profile-dir` isolation automatically (`<profile_dir>/fn64.log`)
/// and otherwise resolves to `<data_dir>/fn64/fn64.log` on every platform.
pub fn log_path(paths: &ProfilePaths) -> PathBuf {
    paths.roms_dir().with_file_name("fn64.log")
}

/// Derive the single rotated backup path (`fn64.log.1`) alongside `path`.
pub fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("fn64.log"));
    name.push(".1");
    path.with_file_name(name)
}

/// Thread-safe bounded rolling logger instance.
pub struct RuntimeLogger {
    path: PathBuf,
    max_bytes: u64,
    lock: Mutex<()>,
}

impl RuntimeLogger {
    pub fn new(path: PathBuf) -> Self {
        Self::with_max_bytes(path, MAX_LOG_BYTES)
    }

    pub fn with_max_bytes(path: PathBuf, max_bytes: u64) -> Self {
        Self {
            path,
            max_bytes: max_bytes.max(MAX_LINE_BYTES as u64),
            lock: Mutex::new(()),
        }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn log(&self, level: Level, subsystem: &str, message: &str) {
        let timestamp = now_utc_timestamp();
        let line = format_line(&timestamp, level, subsystem, message);
        self.write_raw_line(&line);
    }

    fn write_raw_line(&self, line: &str) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(parent) = self.path.parent() else {
            return;
        };
        if !parent.as_os_str().is_empty() && fs::create_dir_all(parent).is_err() {
            return;
        }
        let current_len = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if current_len > 0 && current_len.saturating_add(line.len() as u64) > self.max_bytes {
            let backup = rotated_path(&self.path);
            let _ = fs::remove_file(&backup);
            if fs::rename(&self.path, &backup).is_err() {
                // Best-effort fallback when Windows holds a transient lock on
                // the rotated destination: truncate in place so fn64.log stays
                // bounded without ever panicking gameplay.
                let _ = OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&self.path);
            }
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

static GLOBAL: OnceLock<RuntimeLogger> = OnceLock::new();
static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();

/// Initialize the process-global runtime logger from [`ProfilePaths`].
/// Safe to call multiple times; subsequent calls are no-ops.
pub fn init(paths: &ProfilePaths) {
    let _ = GLOBAL.set(RuntimeLogger::new(log_path(paths)));
}

#[cfg(test)]
pub fn is_initialized() -> bool {
    GLOBAL.get().is_some()
}

/// Write a record if the global logger has been initialized. Never panics.
pub fn log(level: Level, subsystem: &str, message: impl AsRef<str>) {
    if let Some(logger) = GLOBAL.get() {
        logger.log(level, subsystem, message.as_ref());
    }
}

pub fn info(subsystem: &str, message: impl AsRef<str>) {
    log(Level::Info, subsystem, message);
}

pub fn warn(subsystem: &str, message: impl AsRef<str>) {
    log(Level::Warn, subsystem, message);
}

pub fn error(subsystem: &str, message: impl AsRef<str>) {
    log(Level::Error, subsystem, message);
}

/// Format and write only when the global logger is initialized.
#[allow(dead_code)]
pub fn log_fmt(level: Level, subsystem: &str, args: fmt::Arguments<'_>) {
    if let Some(logger) = GLOBAL.get() {
        logger.log(level, subsystem, &args.to_string());
    }
}

/// Install a process-wide location-only panic hook (source file basename and
/// line number, omitting panic payloads and directory paths) before chaining
/// to the previous hook.
pub fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let line = format_panic_record(info);
            error("panic", line);
            previous(info);
        }));
    });
}

fn format_panic_record(info: &std::panic::PanicHookInfo<'_>) -> String {
    let (file, line) = info.location().map_or(("unknown", 0), |site| {
        let file = Path::new(site.file())
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        (file, site.line())
    });
    format!("panic ({file}:{line})")
}

/// Format Unix seconds as `YYYY-MM-DDTHH:MM:SSZ` in pure safe Rust.
pub fn format_utc_timestamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Gregorian civil date from days since 1970-01-01 (Howard Hinnant algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn now_utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format_utc_timestamp(secs)
}

fn sanitize_subsystem(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(32)
        .collect();
    if clean.is_empty() {
        "shell".to_owned()
    } else {
        clean
    }
}

/// Sanitize a log message into single-line printable ASCII with privacy redaction.
pub fn sanitize_message(raw: &str) -> String {
    let mut ascii = String::with_capacity(raw.len().min(MAX_SANITIZE_INPUT_BYTES));
    let mut prev_space = false;
    for ch in raw.chars() {
        if ascii.len() >= MAX_SANITIZE_INPUT_BYTES {
            break;
        }
        let mapped = match ch {
            '\r' | '\n' | '\t' => ' ',
            ' '..='~' => ch,
            _ => '?',
        };
        if mapped == ' ' {
            if !prev_space && !ascii.is_empty() {
                ascii.push(' ');
            }
            prev_space = true;
        } else {
            ascii.push(mapped);
            prev_space = false;
        }
    }
    while ascii.ends_with(' ') {
        ascii.pop();
    }
    redact_sensitive_text(&ascii)
}

/// Path-free classification for [`fn64_rom_intake::RomIntakeError`].
pub fn intake_error_kind(err: &fn64_rom_intake::RomIntakeError) -> String {
    use fn64_rom_intake::RomIntakeError;
    match err {
        RomIntakeError::Io { source, .. } => format!("io({:?})", source.kind()),
        RomIntakeError::NotRegularFile { .. } => "not_regular_file".to_owned(),
        RomIntakeError::ExceedsSizeLimit { limit_bytes, .. } => {
            format!("exceeds_size_limit({limit_bytes})")
        }
        RomIntakeError::TooSmall { len } => format!("too_small({len})"),
        RomIntakeError::NotWordAligned { len } => format!("not_word_aligned({len})"),
        RomIntakeError::UnknownMagic { .. } => "unknown_magic".to_owned(),
        RomIntakeError::ArchiveEmpty => "archive_empty".to_owned(),
        RomIntakeError::AmbiguousArchive { entries } => {
            format!("ambiguous_archive({})", entries.len())
        }
        RomIntakeError::ArchiveCorrupt(_) => "archive_corrupt".to_owned(),
        RomIntakeError::UnsupportedArchiveFormat { format, .. } => {
            format!("unsupported_archive({format})")
        }
        RomIntakeError::ManifestRejected(_) => "manifest_rejected".to_owned(),
        RomIntakeError::CachedRomCorrupt { .. } => "cached_rom_corrupt".to_owned(),
    }
}

/// Path-free classification for [`fn64_rom_intake::PatchError`].
pub fn patch_error_kind(err: &fn64_rom_intake::PatchError) -> String {
    use fn64_rom_intake::PatchError;
    match err {
        PatchError::Io { source, .. } => format!("io({:?})", source.kind()),
        PatchError::NotRegularFile { .. } => "not_regular_file".to_owned(),
        PatchError::PatchFileTooLarge { limit_bytes, .. } => {
            format!("patch_too_large({limit_bytes})")
        }
        PatchError::SourceRomIntake(inner) => {
            format!("source_intake({})", intake_error_kind(inner))
        }
        PatchError::UnsupportedFormat { format, .. } => format!("unsupported_format({format})"),
        PatchError::CorruptPatchChecksum { .. } => "corrupt_patch_checksum".to_owned(),
        PatchError::SourceSizeMismatch { .. } => "source_size_mismatch".to_owned(),
        PatchError::SourceChecksumMismatch { .. } => "source_checksum_mismatch".to_owned(),
        PatchError::TargetChecksumMismatch { .. } => "target_checksum_mismatch".to_owned(),
        PatchError::OutputExceedsLimit { .. } => "output_exceeds_limit".to_owned(),
        PatchError::MalformedPatch { .. } => "malformed_patch".to_owned(),
        PatchError::Vcdiff(_) => "vcdiff_decode_failed".to_owned(),
        PatchError::VcdiffRequiresProfile => "vcdiff_requires_profile".to_owned(),
        PatchError::InvalidDerivedRom { source } => {
            format!("invalid_derived_rom({})", intake_error_kind(source))
        }
        PatchError::NoOpPatch { .. } => "no_op_patch".to_owned(),
    }
}

/// Path-free classification for [`crate::mod_profile::ModProfileError`].
pub fn mod_profile_error_kind(err: &crate::mod_profile::ModProfileError) -> String {
    use crate::mod_profile::ModProfileError;
    match err {
        ModProfileError::Manifest(_) => "manifest".to_owned(),
        ModProfileError::RomIntake(inner) => format!("rom_intake({})", intake_error_kind(inner)),
        ModProfileError::PatchStack(_) => "patch_stack".to_owned(),
        ModProfileError::Discovery(_) => "discovery".to_owned(),
        ModProfileError::Setting { .. } => "setting".to_owned(),
        ModProfileError::MemoryRules { .. } => "memory_rules".to_owned(),
        ModProfileError::MemoryRuleWriterOverlap { .. } => "memory_rule_writer_overlap".to_owned(),
        ModProfileError::TexturePack { .. } => "texture_pack".to_owned(),
        ModProfileError::TexturePackRequiresWgpu { .. } => "texture_pack_requires_wgpu".to_owned(),
        ModProfileError::WasmExtensionsFeatureDisabled => "wasm_extensions_disabled".to_owned(),
        ModProfileError::Extension { .. } => "extension".to_owned(),
        ModProfileError::PermissionMismatch { .. } => "permission_mismatch".to_owned(),
        ModProfileError::ApprovalRequired { .. } => "approval_required".to_owned(),
        ModProfileError::ApprovedReceiptPinMismatch { .. } => {
            "approved_receipt_pin_mismatch".to_owned()
        }
        ModProfileError::CorruptStoredArtifact { .. } => "corrupt_stored_artifact".to_owned(),
        ModProfileError::StorageIo { source, .. } => format!("storage_io({:?})", source.kind()),
    }
}

/// Path-free classification for [`fn64_session::SessionError`].
#[cfg(fn64_runtime_rom)]
pub fn session_error_kind(err: &fn64_session::SessionError) -> String {
    use fn64_session::SessionError;
    match err {
        SessionError::RomTooLarge(_) => "rom_too_large".to_owned(),
        SessionError::Rom(_) => "rom_rejected".to_owned(),
        SessionError::Patch(inner) => format!("patch({})", patch_error_kind(inner)),
        SessionError::BootBankOpen(_) => "boot_bank_open".to_owned(),
        SessionError::Elf(_) => "elf_boot_failed".to_owned(),
        SessionError::GeneratedProgramMismatch => "generated_program_mismatch".to_owned(),
        SessionError::GeneratedProvenanceMismatch(_) => "generated_provenance_mismatch".to_owned(),
        SessionError::InvalidProfileProvenance(_) => "invalid_profile_provenance".to_owned(),
        SessionError::GeneratedClockMismatch { .. } => "generated_clock_mismatch".to_owned(),
        SessionError::ExactCachesNeedSteps(_) => "exact_caches_need_steps".to_owned(),
        SessionError::Bootstrap { stage, .. } => format!("bootstrap({stage})"),
    }
}

/// Extract a privacy-safe relay hostname from a relay URL without credentials,
/// paths, queries, fragments, or raw IP addresses.
pub fn sanitize_relay_host(url: &str) -> String {
    let trimmed = url.trim();
    let rest = trimmed
        .split_once("://")
        .map_or(trimmed, |(_, after)| after);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, after)| after);
    let host = if let Some(inner) = host_port
        .strip_prefix('[')
        .and_then(|s| s.split(']').next())
    {
        inner
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() {
        return "unknown".to_owned();
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return "<ip>".to_owned();
    }
    let clean: String = host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        .take(128)
        .collect();
    if clean.is_empty() {
        "unknown".to_owned()
    } else {
        clean.to_ascii_lowercase()
    }
}

/// Format a full single-line log record guaranteed to be pure ASCII and
/// at most [`MAX_LINE_BYTES`] bytes including its trailing `\n`.
pub fn format_line(timestamp: &str, level: Level, subsystem: &str, message: &str) -> String {
    let subsys = sanitize_subsystem(subsystem);
    let msg = sanitize_message(message);
    let prefix = format!("[{timestamp}] [{}] [{subsys}] ", level.as_str());
    let max_body = MAX_LINE_BYTES.saturating_sub(prefix.len() + 1);
    let mut out = String::with_capacity((prefix.len() + msg.len() + 1).min(MAX_LINE_BYTES));
    out.push_str(&prefix);
    if msg.len() <= max_body {
        out.push_str(&msg);
    } else if max_body >= 3 {
        out.push_str(&msg[..max_body - 3]);
        out.push_str("...");
    } else {
        out.push_str(&msg[..max_body]);
    }
    out.push('\n');
    out
}

fn redact_sensitive_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_bearer = false;
    for (idx, raw_token) in input.split(' ').enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if prev_bearer {
            out.push_str("<redacted>");
            prev_bearer = false;
            continue;
        }
        if raw_token.eq_ignore_ascii_case("bearer") {
            out.push_str(raw_token);
            prev_bearer = true;
            continue;
        }
        let (redacted, swallow_rest) = redact_token(raw_token);
        out.push_str(&redacted);
        if swallow_rest {
            // Fail closed after any detected filesystem path so spaces inside
            // user folder or filenames can never leak in subsequent tokens.
            break;
        }
    }
    out
}

fn is_leading_wrapper(b: u8) -> bool {
    matches!(b, b'(' | b'"' | b'\'' | b'<' | b'`')
}

fn is_trailing_wrapper(b: u8) -> bool {
    matches!(b, b')' | b'"' | b'\'' | b',' | b';' | b'>' | b'`' | b':' | b'.')
}

fn redact_token(token: &str) -> (String, bool) {
    let mut start = token
        .bytes()
        .take_while(|b| is_leading_wrapper(*b))
        .count();
    let mut end = token.len()
        - token[start..]
            .bytes()
            .rev()
            .take_while(|b| is_trailing_wrapper(*b))
            .count();

    // Strip `[` / `]` wrappers too unless the inner slice is a bracketed IPv6 literal.
    while start < end && token.as_bytes()[start] == b'[' {
        let candidate = &token[start..end];
        if is_bracketed_ipv6_token(candidate) {
            break;
        }
        start += 1;
        while start < end && is_leading_wrapper(token.as_bytes()[start]) {
            start += 1;
        }
    }
    while start < end && token.as_bytes()[end - 1] == b']' {
        let candidate = &token[start..end];
        if is_bracketed_ipv6_token(candidate) {
            break;
        }
        end -= 1;
        while start < end && is_trailing_wrapper(token.as_bytes()[end - 1]) {
            end -= 1;
        }
    }

    let prefix = &token[..start];
    let core = &token[start..end];
    let suffix = &token[end..];

    let (redacted, swallow_rest) = redact_core(core);
    if swallow_rest {
        (format!("{prefix}{redacted}"), true)
    } else {
        (format!("{prefix}{redacted}{suffix}"), false)
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let key_lower = key.trim_start_matches(['#', '?', '&']).to_ascii_lowercase();
    matches!(
        key_lower.as_str(),
        "key"
            | "psk"
            | "secret"
            | "host_secret"
            | "token"
            | "access_token"
            | "api_key"
            | "invite"
            | "invite_code"
            | "join_code"
            | "room_code"
            | "code"
            | "room"
            | "password"
            | "auth"
    )
}

fn is_sensitive_url(core: &str) -> bool {
    let Some((scheme, after_scheme)) = core.split_once("://") else {
        return false;
    };
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return false;
    }
    if scheme.eq_ignore_ascii_case("fn64") {
        return true;
    }
    let lower = core.to_ascii_lowercase();
    if lower.contains('#')
        || lower.contains('?')
        || lower.contains('@')
        || lower.contains("/room/")
        || lower.contains("/join/")
    {
        return true;
    }
    // Redact any URL whose authority host is a raw IPv4 or IPv6 literal.
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, after)| after);
    is_ip_address_token(host_port)
}

fn redact_value_once(val: &str) -> String {
    if val.is_empty() {
        return String::new();
    }
    let lower = val.to_ascii_lowercase();
    if is_sensitive_url(val) {
        return "<redacted-url>".to_owned();
    }
    if lower.starts_with("#key=")
        || lower.starts_with("#psk=")
        || lower.starts_with("%23key%3d")
        || lower.starts_with("%23psk%3d")
    {
        return "<redacted>".to_owned();
    }
    if is_sensitive_path(val) {
        return "<path>".to_owned();
    }
    if is_ip_address_token(val) {
        return "<ip>".to_owned();
    }
    val.to_owned()
}

fn redact_query_params(core: &str) -> String {
    let mut out = String::with_capacity(core.len());
    let mut rest = core;
    if let Some(after_q) = rest.strip_prefix('?') {
        out.push('?');
        rest = after_q;
    }
    for (idx, part) in rest.split('&').enumerate() {
        if idx > 0 {
            out.push('&');
        }
        if let Some((k, v)) = part.split_once('=') {
            if is_sensitive_key(k) {
                out.push_str(k);
                out.push_str("=<redacted>");
            } else {
                out.push_str(k);
                out.push('=');
                out.push_str(&redact_value_once(v));
            }
        } else {
            out.push_str(&redact_value_once(part));
        }
    }
    out
}

fn redact_core(core: &str) -> (String, bool) {
    if core.is_empty() {
        return (String::new(), false);
    }
    let lower = core.to_ascii_lowercase();

    // 1. Fail-closed full filesystem paths (swallows remainder of line).
    if is_sensitive_path(core) {
        return ("<path>".to_owned(), true);
    }

    // 2. Fragment or encoded secret markers (`#key=...`, `#psk=...`, `%23psk%3D...`).
    if lower.starts_with("#key=")
        || lower.starts_with("#psk=")
        || lower.starts_with("%23key%3d")
        || lower.starts_with("%23psk%3d")
    {
        return ("<redacted>".to_owned(), false);
    }

    // 3. Bare URLs containing `://` before any `=` key assignment.
    if let Some(scheme_pos) = core.find("://") {
        let eq_pos = core.find('=');
        if eq_pos.is_none_or(|eq| scheme_pos < eq) {
            if is_sensitive_url(core) {
                return ("<redacted-url>".to_owned(), false);
            }
            return (core.to_owned(), false);
        }
    }

    // 4. Query-string / `&`-delimited key=value pairs (`?x=1&token=...`).
    if (core.starts_with('?') || core.contains('&')) && core.contains('=') {
        return (redact_query_params(core), false);
    }

    // 5. Single `key=value` pair (non-recursive).
    if let Some((key, val)) = core.split_once('=') {
        if !key.contains('/') && !key.contains('\\') {
            if is_sensitive_key(key) {
                return (format!("{key}=<redacted>"), false);
            }
            if is_sensitive_path(val) {
                return (format!("{key}=<path>"), true);
            }
            let redacted_val = redact_value_once(val);
            return (format!("{key}={redacted_val}"), false);
        }
    }

    // 6. Raw IPv4 or IPv6 addresses (with optional :port).
    if is_ip_address_token(core) {
        return ("<ip>".to_owned(), false);
    }

    (core.to_owned(), false)
}

fn is_sensitive_path(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("/users/")
        || lower.starts_with("/home/")
        || lower.starts_with("/var/")
        || lower.starts_with("/tmp/")
        || lower.starts_with("/private/")
        || lower.starts_with("/media/")
        || lower.starts_with("/run/media/")
        || lower.starts_with("/volumes/")
        || lower.starts_with("/mnt/")
        || token.starts_with("\\\\")
    {
        return true;
    }
    let bytes = token.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn is_bracketed_ipv6_token(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('[') else {
        return false;
    };
    let Some((inside, after)) = rest.split_once(']') else {
        return false;
    };
    let addr_part = inside.split('%').next().unwrap_or(inside);
    addr_part.parse::<std::net::Ipv6Addr>().is_ok()
        && (after.is_empty()
            || after
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
}

fn is_ip_address_token(token: &str) -> bool {
    // Bracketed IPv6 with optional :port, e.g. `[2001:db8::9]:1234` or `[::1]`.
    if is_bracketed_ipv6_token(token) {
        return true;
    }

    // Bare IPv6 with optional `%zone` (e.g. `fe80::8123%4` or `2001:db8::1`).
    let ipv6_candidate = token.split('%').next().unwrap_or(token);
    if ipv6_candidate.contains(':') && ipv6_candidate.parse::<std::net::Ipv6Addr>().is_ok() {
        return true;
    }

    // Bare IPv4 with optional `:port` (e.g. `192.0.2.7` or `192.0.2.7:4200` or `203.0.113.9:99999`).
    let ipv4_candidate = match token.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => token,
    };
    ipv4_candidate.parse::<std::net::Ipv4Addr>().is_ok()
}

/// Zero-allocation session-wide field timing accumulator for exit summaries.
///
/// Records every paced field's pump wall cost in 0.1 ms buckets up to 102.3 ms
/// (plus an overflow bucket), giving exact session `fields_run`, `avg_ms`,
/// `max_ms`, and 0.1 ms-accurate `p95_ms` with O(1) cost on the hot path.
#[allow(dead_code)]
pub struct SessionPerfTracker {
    fields_run: u64,
    over_budget_fields: u64,
    total_ns: u128,
    max_ns: u64,
    buckets: [u64; Self::NUM_BUCKETS + 1],
}

#[allow(dead_code)]
impl SessionPerfTracker {
    const BUCKET_US: u64 = 100;
    const NUM_BUCKETS: usize = 1024;

    pub fn new() -> Self {
        Self {
            fields_run: 0,
            over_budget_fields: 0,
            total_ns: 0,
            max_ns: 0,
            buckets: [0; Self::NUM_BUCKETS + 1],
        }
    }

    pub fn record(&mut self, pump_wall: Duration, budget: Duration) {
        self.fields_run = self.fields_run.saturating_add(1);
        if pump_wall > budget {
            self.over_budget_fields = self.over_budget_fields.saturating_add(1);
        }
        let ns = pump_wall.as_nanos();
        self.total_ns = self.total_ns.saturating_add(ns);
        let ns_u64 = u64::try_from(ns).unwrap_or(u64::MAX);
        if ns_u64 > self.max_ns {
            self.max_ns = ns_u64;
        }
        let us = ns_u64 / 1_000;
        let idx = ((us / Self::BUCKET_US) as usize).min(Self::NUM_BUCKETS);
        self.buckets[idx] = self.buckets[idx].saturating_add(1);
    }

    pub fn summary(&self) -> SessionPerfSummary {
        if self.fields_run == 0 {
            return SessionPerfSummary::default();
        }
        let avg_ms = (self.total_ns as f64) / (self.fields_run as f64 * 1_000_000.0);
        let max_ms = (self.max_ns as f64) / 1_000_000.0;
        let target = ((self.fields_run as f64) * 0.95).ceil() as u64;
        let target = target.clamp(1, self.fields_run);
        let mut cumulative = 0u64;
        let mut p95_ms = max_ms;
        for (idx, &count) in self.buckets.iter().enumerate() {
            cumulative = cumulative.saturating_add(count);
            if cumulative >= target {
                if idx < Self::NUM_BUCKETS {
                    p95_ms = (((idx + 1) as u64) * Self::BUCKET_US) as f64 / 1_000.0;
                    p95_ms = p95_ms.min(max_ms);
                } else {
                    p95_ms = max_ms;
                }
                break;
            }
        }
        SessionPerfSummary {
            fields_run: self.fields_run,
            over_budget_fields: self.over_budget_fields,
            avg_ms,
            p95_ms,
            max_ms,
        }
    }
}

impl Default for SessionPerfTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[allow(dead_code)]
pub struct SessionPerfSummary {
    pub fields_run: u64,
    pub over_budget_fields: u64,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn utc_timestamp_formatter_handles_epoch_leap_days_and_year_rollover() {
        assert_eq!(format_utc_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_timestamp(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(format_utc_timestamp(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(format_utc_timestamp(1_735_689_599), "2024-12-31T23:59:59Z");
        assert_eq!(format_utc_timestamp(1_735_689_600), "2025-01-01T00:00:00Z");
    }

    #[test]
    fn profile_dir_isolates_runtime_log_path_from_platform_dirs() {
        let isolated = ProfilePaths::resolve_with_platform_dirs(
            Some(Path::new("/tmp/fn64-isolated-profile")),
            Some(PathBuf::from("/Users/dev/Library/Application Support")),
            Some(PathBuf::from("/Users/dev/Library/Application Support")),
        );
        assert_eq!(
            log_path(&isolated),
            PathBuf::from("/tmp/fn64-isolated-profile/fn64.log")
        );
        assert_eq!(
            rotated_path(&log_path(&isolated)),
            PathBuf::from("/tmp/fn64-isolated-profile/fn64.log.1")
        );

        let default_linux = ProfilePaths::resolve_with_platform_dirs(
            None,
            Some(PathBuf::from("/home/p/.config")),
            Some(PathBuf::from("/home/p/.local/share")),
        );
        assert_eq!(
            log_path(&default_linux),
            PathBuf::from("/home/p/.local/share/fn64/fn64.log")
        );
    }

    #[test]
    fn rotation_at_one_mib_moves_active_log_to_dot_one_and_bounds_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = log_path(&ProfilePaths::resolve(Some(dir.path())));
        let backup = rotated_path(&path);
        let logger = RuntimeLogger::new(path.clone());

        // Write ~1.3 MiB of 1 KiB records to trigger rotation past MAX_LOG_BYTES (1 MiB).
        let payload = "x".repeat(950);
        for i in 0..1400 {
            logger.log(Level::Info, "perf", &format!("entry={i} data={payload}"));
        }

        assert!(path.is_file(), "active fn64.log must exist after rotation");
        assert!(backup.is_file(), "rotated fn64.log.1 must exist after >1 MiB");
        let active_len = fs::metadata(&path).unwrap().len();
        let backup_len = fs::metadata(&backup).unwrap().len();
        assert!(
            active_len > 0 && active_len <= MAX_LOG_BYTES,
            "active log size {active_len} must stay within 1 MiB"
        );
        assert!(
            backup_len > 0 && backup_len <= MAX_LOG_BYTES,
            "rotated backup size {backup_len} must stay within 1 MiB"
        );

        // Trigger a second rotation to confirm prior .1 is replaced cleanly.
        for i in 1400..2800 {
            logger.log(Level::Info, "perf", &format!("entry={i} data={payload}"));
        }
        let backup_text = fs::read_to_string(&backup).unwrap();
        assert!(backup_text.contains("entry=1400"));
        assert!(!backup_text.contains("entry=0 "));
        assert!(fs::metadata(&path).unwrap().len() <= MAX_LOG_BYTES);
    }

    #[test]
    fn concurrent_writes_preserve_whole_valid_lines_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let path = log_path(&ProfilePaths::resolve(Some(dir.path())));
        let logger = Arc::new(RuntimeLogger::new(path.clone()));

        let mut handles = Vec::new();
        for tid in 0..8 {
            let logger = Arc::clone(&logger);
            handles.push(thread::spawn(move || {
                for seq in 0..50 {
                    logger.log(Level::Info, "worker", &format!("tid={tid} seq={seq}"));
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 8 * 50);
        for line in lines {
            assert!(line.is_ascii(), "log line must be pure ASCII: {line}");
            assert!(line.starts_with("[20") || line.starts_with("[19"));
            assert!(line.contains("] [INFO] [worker] tid="));
        }
    }

    #[test]
    fn newline_sanitization_and_line_truncation_prevent_log_injection() {
        let injected = "ok\n[2026-01-01T00:00:00Z] [ERROR] [fake] forged\r\nsecond\t\u{2603}";
        let line = format_line("2026-12-30T20:00:00Z", Level::Warn, "intake", injected);
        assert_eq!(line.matches('\n').count(), 1);
        assert!(line.ends_with('\n'));
        assert!(!line.contains('\r'));
        assert!(line.is_ascii());
        assert!(line.contains("ok [2026-01-01T00:00:00Z] [ERROR] [fake] forged second ?"));

        let oversized = "a".repeat(5000);
        let truncated = format_line("2026-12-30T20:00:00Z", Level::Error, "homebrew", &oversized);
        assert_eq!(truncated.len(), MAX_LINE_BYTES);
        assert!(truncated.ends_with("...\n"));
        assert!(truncated.is_ascii());
    }

    #[test]
    fn redaction_strips_secrets_invites_ips_and_home_paths_while_keeping_metrics() {
        let dirty = concat!(
            "invite=ABCD12 fn64://room/ABCD12#key=secret123 ",
            "https://fn64.app/room/ABCD12#psk=topsecret ",
            "wss://user:pass@relay.example/ws?token=xyz ",
            "Bearer my-secret-jwt ",
            "192.0.2.7:4200 [2001:db8::9]:1234 fe80::8123%4 ",
            "/Users/alice/ROMs/game.z64 /home/bob/game.z64 ",
            r"C:\Users\carol\AppData\Roaming\fn64\roms\game.z64 \\host\share\rom.z64 ",
            "code=XYZ999 psk=abc123 host_secret=topsecret"
        );
        let clean = sanitize_message(dirty);
        for forbidden in [
            "ABCD12",
            "secret123",
            "topsecret",
            "user:pass",
            "my-secret-jwt",
            "192.0.2.7",
            "2001:db8",
            "fe80::8123",
            "alice",
            "bob",
            "carol",
            "XYZ999",
            "abc123",
            "host\\share",
        ] {
            assert!(!clean.contains(forbidden), "leaked {forbidden} in: {clean}");
        }

        // Benign observability metrics must stay intact.
        let benign = "version=0.1.0 avg_ms=4.12 p95_ms=8.40 status=503 host=github.com sha8=e6b72eb1 adapter=\"NVIDIA GeForce RTX 5070\" exit_code=0";
        assert_eq!(sanitize_message(benign), benign);

        // Extended secret parameter names and query strings (N2).
        let extended = "invite_code=ABC123 join_code=DEF456 access_token=tok99 api_key=key99 ?x=1&token=qsecret&psk=qpsk";
        let clean_ext = sanitize_message(extended);
        for forbidden in ["ABC123", "DEF456", "tok99", "key99", "qsecret", "qpsk"] {
            assert!(
                !clean_ext.contains(forbidden),
                "leaked {forbidden} in: {clean_ext}"
            );
        }
        assert!(clean_ext.contains("?x=1&token=<redacted>&psk=<redacted>"));

        // Relay host extraction strips credentials, paths, queries, fragments, and IPs.
        assert_eq!(
            sanitize_relay_host("wss://user:pass@relay.fn64.app:443/v1?auth=1#psk=2"),
            "relay.fn64.app"
        );
        assert_eq!(sanitize_relay_host("ws://127.0.0.1:4200/room"), "<ip>");
        assert_eq!(sanitize_relay_host("ws://[::1]:4200/room"), "<ip>");
        assert_eq!(sanitize_relay_host("ws://localhost:4200/room"), "localhost");
    }

    #[test]
    fn path_redaction_fails_closed_across_spaces_and_mount_prefixes() {
        let win_spaces = sanitize_message(
            r"C:\Users\John Smith\Downloads\Family Photos 2024.zip: bad header",
        );
        assert_eq!(win_spaces, "<path>");

        let mac_spaces = sanitize_message(
            "load failed: /Users/alice/Downloads/My Game (USA).z64",
        );
        assert_eq!(mac_spaces, "load failed: <path>");

        for sample in [
            "/media/alice/USB/game.z64",
            "/run/media/alice/USB/game.z64",
            "/Volumes/AliceDrive/My Rom.z64",
            "/mnt/user/private/game.z64",
            "/tmp/user-drop/secret.zip",
            "/var/tmp/secret.zip",
        ] {
            let clean = sanitize_message(sample);
            assert_eq!(clean, "<path>", "failed to redact {sample}: got {clean}");
        }
    }

    #[test]
    fn backtick_wrapped_urls_and_punctuated_ips_are_redacted() {
        let cred_url = sanitize_message(
            "invalid relay URL `wss://user:pass@relay.example/ws?token=xyz`",
        );
        assert_eq!(cred_url, "invalid relay URL `<redacted-url>`");

        let ip_url = sanitize_message("invalid relay URL `ws://203.0.113.9:99999`");
        assert_eq!(ip_url, "invalid relay URL `<redacted-url>`");

        assert_eq!(sanitize_message("ws://203.0.113.9/ws"), "<redacted-url>");
        assert_eq!(
            sanitize_message("https://[2001:db8::9]:8443/path"),
            "<redacted-url>"
        );
        assert_eq!(sanitize_message("203.0.113.9:4200:"), "<ip>:");
        assert_eq!(sanitize_message("203.0.113.9."), "<ip>.");

        // Pathological repeated '=' input stays bounded and linear (N4).
        let repeated_eq = "=".repeat(10_000);
        let line = format_line("2026-12-30T20:00:00Z", Level::Info, "test", &repeated_eq);
        assert_eq!(line.len(), MAX_LINE_BYTES);
    }

    #[test]
    fn uninitialized_or_unwritable_logger_fails_silently_without_panicking() {
        // An unwritable target (directory at log path) must not panic.
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("fn64.log");
        fs::create_dir_all(&blocked).unwrap();
        let logger = RuntimeLogger::new(blocked);
        logger.log(Level::Error, "test", "must fail silently");
    }

    #[test]
    fn session_perf_tracker_computes_avg_p95_and_over_budget_counts() {
        let mut tracker = SessionPerfTracker::new();
        let budget = Duration::from_micros(16_667);
        for i in 1..=100 {
            let ms = if i <= 95 { 4 } else { 20 };
            tracker.record(Duration::from_millis(ms), budget);
        }
        let summary = tracker.summary();
        assert_eq!(summary.fields_run, 100);
        assert_eq!(summary.over_budget_fields, 5);
        assert!((summary.avg_ms - 4.8).abs() < 0.01);
        assert!((summary.p95_ms - 4.0).abs() <= 0.11);
        assert!((summary.max_ms - 20.0).abs() < 0.01);
    }

    #[test]
    fn panic_hook_logs_location_only_and_excludes_payloads_and_paths() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        init(&paths);
        assert!(is_initialized());
        install_panic_hook();
        let _ = std::panic::catch_unwind(|| {
            panic!("private marker /Users/alice/secret.z64 fn64://room/ABCD12#key=secret")
        });
        warn("intake", "ROM rejected");
        let log = fs::read_to_string(log_path(&paths)).unwrap();
        assert!(log.contains("[ERROR] [panic] panic (runtime_log.rs:"));
        assert!(!log.contains(['/', '\\']));
        assert!(log.contains("ROM rejected"));
        assert!(!log.contains("private marker"));
        assert!(!log.contains("alice"));
        assert!(!log.contains("ABCD12"));
        assert!(!log.contains("secret"));
        assert!(!log.contains(dir.path().to_str().unwrap()));
    }
}
