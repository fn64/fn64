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

/// Install a process-wide panic hook that logs sanitized panic location and
/// message through the runtime log before chaining to the previous hook.
pub fn install_panic_hook() {
    install_panic_hook_inner(true);
}

/// Install a location-only panic hook (basename + line, omitting payload text)
/// for `windows_startup::install_log` compatibility.
#[cfg(any(windows, test))]
pub fn install_location_only_panic_hook() {
    install_panic_hook_inner(false);
}

fn install_panic_hook_inner(include_message: bool) {
    PANIC_HOOK_INSTALLED.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let line = format_panic_record(info, include_message);
            error("panic", line);
            previous(info);
        }));
    });
}

fn format_panic_record(info: &std::panic::PanicHookInfo<'_>, include_message: bool) -> String {
    let (file, line) = info.location().map_or(("unknown", 0), |site| {
        let file = Path::new(site.file())
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        (file, site.line())
    });
    if !include_message {
        return format!("panic ({file}:{line})");
    }
    let payload = if let Some(msg) = info.payload().downcast_ref::<&str>() {
        *msg
    } else if let Some(msg) = info.payload().downcast_ref::<String>() {
        msg.as_str()
    } else {
        "non-string panic payload"
    };
    let clean = sanitize_panic_message(payload);
    if clean.is_empty() {
        format!("panic ({file}:{line})")
    } else {
        format!("panic ({file}:{line}): {clean}")
    }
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
    let mut ascii = String::with_capacity(raw.len().min(MAX_LINE_BYTES));
    let mut prev_space = false;
    for ch in raw.chars() {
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

/// Sanitize a panic payload so it never leaks secrets, IPs, or path separators.
pub fn sanitize_panic_message(raw: &str) -> String {
    sanitize_message(raw).replace(['/', '\\'], "_")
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
        out.push_str(&redact_token(raw_token));
    }
    out
}

fn redact_token(token: &str) -> String {
    let leading_len = token
        .bytes()
        .take_while(|b| matches!(b, b'(' | b'[' | b'"' | b'\'' | b'<'))
        .count();
    let trailing_len = token[leading_len..]
        .bytes()
        .rev()
        .take_while(|b| matches!(b, b')' | b']' | b'"' | b'\'' | b',' | b';' | b'>'))
        .count();
    // Keep bracketed IPv6 tokens like `[2001:db8::9]:1234` intact for IP check.
    let (prefix, core, suffix) = if token.starts_with('[') && token.contains(']') {
        ("", token, "")
    } else {
        let end = token.len().saturating_sub(trailing_len);
        (&token[..leading_len], &token[leading_len..end], &token[end..])
    };

    let redacted = redact_core(core);
    format!("{prefix}{redacted}{suffix}")
}

fn redact_core(core: &str) -> String {
    if core.is_empty() {
        return String::new();
    }
    let lower = core.to_ascii_lowercase();

    // 1. Invite URLs, room links, or URLs carrying credentials/secrets/fragments.
    if lower.starts_with("fn64://")
        || ((lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("ws://")
            || lower.starts_with("wss://"))
            && (lower.contains('#')
                || lower.contains('?')
                || lower.contains('@')
                || lower.contains("/room/")
                || lower.contains("/join/")))
    {
        return "<redacted-url>".to_owned();
    }

    // 2. Fragment or encoded secret markers (`#key=...`, `#psk=...`, `%23psk%3D...`).
    if lower.starts_with("#key=")
        || lower.starts_with("#psk=")
        || lower.starts_with("%23key%3d")
        || lower.starts_with("%23psk%3d")
    {
        return "<redacted>".to_owned();
    }

    // 3. Key=value pairs whose key names a secret/invite or whose value is sensitive.
    if let Some((key, val)) = core.split_once('=') {
        let key_lower = key.trim_start_matches(['#', '?', '&']).to_ascii_lowercase();
        if matches!(
            key_lower.as_str(),
            "key"
                | "psk"
                | "secret"
                | "host_secret"
                | "token"
                | "invite"
                | "room_code"
                | "code"
                | "room"
                | "password"
                | "auth"
        ) {
            return format!("{key}=<redacted>");
        }
        let redacted_val = redact_core(val);
        return format!("{key}={redacted_val}");
    }

    // 4. Full local home / Windows drive / UNC filesystem paths.
    if is_sensitive_path(core) {
        return "<path>".to_owned();
    }

    // 5. Raw IPv4 or IPv6 addresses (with optional :port).
    if is_ip_address_token(core) {
        return "<ip>".to_owned();
    }

    core.to_owned()
}

fn is_sensitive_path(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("/users/")
        || lower.starts_with("/home/")
        || lower.starts_with("/var/folders/")
        || lower.starts_with("/private/var/folders/")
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

fn is_ip_address_token(token: &str) -> bool {
    // Bracketed IPv6 with optional :port, e.g. `[2001:db8::9]:1234` or `[::1]`.
    if let Some(rest) = token.strip_prefix('[') {
        if let Some((inside, after)) = rest.split_once(']') {
            let addr_part = inside.split('%').next().unwrap_or(inside);
            if addr_part.parse::<std::net::Ipv6Addr>().is_ok()
                && (after.is_empty()
                    || after
                        .strip_prefix(':')
                        .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
            {
                return true;
            }
        }
    }

    // Bare IPv6 with optional `%zone` (e.g. `fe80::8123%4` or `2001:db8::1`).
    let ipv6_candidate = token.split('%').next().unwrap_or(token);
    if ipv6_candidate.contains(':') && ipv6_candidate.parse::<std::net::Ipv6Addr>().is_ok() {
        return true;
    }

    // Bare IPv4 with optional `:port` (e.g. `192.0.2.7` or `192.0.2.7:4200`).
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
    fn panic_hook_logs_sanitized_location_and_message_through_global_logger() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        init(&paths);
        assert!(is_initialized());
        install_panic_hook();
        let _ = std::panic::catch_unwind(|| {
            panic!("boom /Users/alice/secret.z64 fn64://room/ABCD12#key=secret")
        });
        let text = fs::read_to_string(log_path(&paths)).unwrap();
        assert!(text.contains("[ERROR] [panic] panic (runtime_log.rs:"));
        assert!(text.contains("boom"));
        assert!(!text.contains("alice"));
        assert!(!text.contains("ABCD12"));
        assert!(!text.contains("secret"));
    }

    #[test]
    fn location_only_panic_hook_matches_windows_startup_privacy_contract() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        init(&paths);
        install_location_only_panic_hook();
        let _ = std::panic::catch_unwind(|| panic!("private marker"));
        warn("intake", "ROM rejected");
        let log = fs::read_to_string(log_path(&paths)).unwrap();
        assert!(log.contains("panic (runtime_log.rs:"));
        assert!(!log.contains(['/', '\\']));
        assert!(log.contains("ROM rejected"));
        assert!(!log.contains("private marker"));
        assert!(!log.contains(dir.path().to_str().unwrap()));
    }
}
