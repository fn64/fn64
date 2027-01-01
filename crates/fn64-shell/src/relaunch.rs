//! Clean process relaunch (`execv` on Unix, spawn + exit on Windows) for the
//! pre-boot ROM Linker and `requires_restart` settings.
//!
//! Because `fn64-abi` and guest RDRAM are process-lifetime invariants once
//! `boot_thread0` runs, switching to a newly linked ROM or applying a boot-time
//! setting always flushes durable state and replaces the process image cleanly
//! instead of tearing down and re-entering guest coroutines in place.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// A ROM that was checked: `rom_drop::vet_rom`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VettedRom {
    /// Absolute, as the shelf names it.
    pub path: std::path::PathBuf,
    pub sha256: String,
}

/// Suppress any `memory-rules` from `fn64.toml` when launching a different ROM
/// from the home window, dropping a ROM, or spawning an online room runner.
pub const NO_MEMORY_RULES_FLAG: &str = "--no-memory-rules";

/// Suppress any `mod-profile` from `fn64.toml` when launching an unmodified
/// ROM, switching games, dropping a ROM, launching a legacy patch, or spawning
/// an online room runner.
pub const NO_MOD_PROFILE_FLAG: &str = "--no-mod-profile";

/// Internal receipt pin passed from the home window to the child process.
pub const APPROVED_MOD_RECEIPT_FLAG: &str = "--approved-mod-receipt";

/// Internal calm notice passed when returning cleanly from a stopped game to Home.
pub const HOME_NOTICE_FLAG: &str = "--home-notice";

/// Internal parent `fn64` shell executable path passed to a native per-game
/// child so returning to Home reopens the installed shell rather than the
/// per-game binary.
pub const HOME_EXE_FLAG: &str = "--home-exe";

/// Internal marker passed when returning cleanly to Home so a ROM configured in
/// `fn64.toml`, `FN64_ROM`, or `ROM` never immediately reboots a game.
pub const RETURN_TO_HOME_FLAG: &str = "--return-to-home";

/// Strip any `--memory-rules` argument (in either spelling) and ensure
/// `--no-memory-rules` is present so `fn64.toml` rules cannot leak into this
/// launch.
pub fn without_memory_rules(argv: Vec<OsString>) -> Vec<OsString> {
    let mut args = without_option(&argv, "--memory-rules");
    if !args.iter().any(|arg| arg == NO_MEMORY_RULES_FLAG) {
        args.push(NO_MEMORY_RULES_FLAG.into());
    }
    args
}

/// Strip `--mod-profile` and `--approved-mod-receipt` (in either spelling) and
/// ensure `--no-mod-profile` is present once so a configured `mod-profile`
/// cannot leak into this launch.
pub fn without_mod_profile(argv: Vec<OsString>) -> Vec<OsString> {
    let args = without_option(&argv, "--mod-profile");
    let mut args = without_option(&args, APPROVED_MOD_RECEIPT_FLAG);
    if !args.iter().any(|arg| arg == NO_MOD_PROFILE_FLAG) {
        args.push(NO_MOD_PROFILE_FLAG.into());
    }
    args
}

/// Extract the last value of `option` (in either `--opt val` or `--opt=val`
/// spelling) in `args`, if any.
fn existing_option_arg(args: &[OsString], option: &str) -> Option<OsString> {
    let joined = format!("{option}=");
    let mut found = None;
    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];
        if arg == option {
            if let Some(val) = args.get(i + 1) {
                found = Some(val.clone());
                i += 2;
                continue;
            }
        } else if let Some(s) = arg.to_str().and_then(|s| s.strip_prefix(&joined)) {
            found = Some(OsString::from(s));
        }
        i += 1;
    }
    found
}

/// Extract the last `--rom` argument value in `args`, if any.
fn existing_rom_arg(args: &[OsString]) -> Option<OsString> {
    existing_option_arg(args, "--rom")
}

/// Construct the argv list for relaunching the current executable.
///
/// When `rom_override` is `Some(path)`, any existing `--rom <val>` or
/// `--rom=<val>` argument in `current_args` is stripped and replaced with
/// `--rom <path>`, while preserving all other flags (`--profile-dir`,
/// `--render`, `--boot-context`, `--settings`, etc.). If `rom_override`
/// switches away from a different `--rom` while `--patch` or `--memory-rules`
/// was passed, those flags are stripped and `--no-patch` / `--no-memory-rules`
/// are emitted so patches and rules cannot leak across ROMs.
pub fn build_relaunch_argv(current_args: &[OsString], rom_override: Option<&Path>) -> Vec<OsString> {
    let normalized = crate::cli::normalize_rom_argv(current_args.to_vec());
    let current_args = normalized.as_slice();
    let rom_changed = rom_override.is_some_and(|new_rom| {
        existing_rom_arg(current_args).is_none_or(|old| Path::new(&old) != new_rom)
    });
    let explicit_rom_changed = rom_override.is_some_and(|new_rom| {
        existing_rom_arg(current_args).is_some_and(|old| Path::new(&old) != new_rom)
    });
    let had_patch = current_args.iter().any(|arg| {
        arg == "--patch" || arg.to_str().is_some_and(|s| s.starts_with("--patch="))
    });
    let strip_patch = explicit_rom_changed && had_patch;
    let had_memory_rules = current_args.iter().any(|arg| {
        arg == "--memory-rules"
            || arg
                .to_str()
                .is_some_and(|s| s.starts_with("--memory-rules="))
    });
    let strip_memory_rules = rom_changed && had_memory_rules;
    let had_mod_profile = current_args.iter().any(|arg| {
        arg == "--mod-profile"
            || arg == APPROVED_MOD_RECEIPT_FLAG
            || arg.to_str().is_some_and(|s| {
                s.starts_with("--mod-profile=") || s.starts_with("--approved-mod-receipt=")
            })
    });
    let strip_mod_profile = explicit_rom_changed && had_mod_profile;

    let mut out = Vec::with_capacity(current_args.len() + 4);
    if let Some(first) = current_args.first() {
        out.push(first.clone());
    }
    let mut i = 1;
    while i < current_args.len() {
        let arg = &current_args[i];
        // `--no-native` is for one launch; a restart may be to go native.
        if arg == "--no-native" {
            i += 1;
            continue;
        }
        // `--room-invite` or a bare invite URL opens the Home window's
        // Invite Preflight card and never belongs on a launched game or room runner
        // child process.
        if arg == "--room-invite" {
            i += if i + 1 < current_args.len() { 2 } else { 1 };
            continue;
        }
        if arg.to_str().is_some_and(|s| s.starts_with("--room-invite="))
            || crate::cli::is_room_deep_link_arg(arg)
        {
            i += 1;
            continue;
        }
        if strip_patch {
            if arg == "--patch" {
                i += if i + 1 < current_args.len() { 2 } else { 1 };
                continue;
            }
            if arg.to_str().is_some_and(|s| s.starts_with("--patch=")) {
                i += 1;
                continue;
            }
        }
        if strip_memory_rules {
            if arg == "--memory-rules" {
                i += if i + 1 < current_args.len() { 2 } else { 1 };
                continue;
            }
            if arg
                .to_str()
                .is_some_and(|s| s.starts_with("--memory-rules="))
            {
                i += 1;
                continue;
            }
        }
        if strip_mod_profile {
            if arg == "--mod-profile" || arg == APPROVED_MOD_RECEIPT_FLAG {
                i += if i + 1 < current_args.len() { 2 } else { 1 };
                continue;
            }
            if arg.to_str().is_some_and(|s| {
                s.starts_with("--mod-profile=") || s.starts_with("--approved-mod-receipt=")
            }) {
                i += 1;
                continue;
            }
        }
        if rom_override.is_some() {
            if arg == "--rom" {
                // Skip both `--rom` and its value if present.
                i += if i + 1 < current_args.len() { 2 } else { 1 };
                continue;
            }
            if let Some(s) = arg.to_str() {
                if s.starts_with("--rom=") {
                    i += 1;
                    continue;
                }
            }
        }
        out.push(arg.clone());
        i += 1;
    }
    if strip_patch && !out.iter().any(|arg| arg == NO_PATCH_FLAG) {
        out.push(NO_PATCH_FLAG.into());
    }
    if strip_memory_rules && !out.iter().any(|arg| arg == NO_MEMORY_RULES_FLAG) {
        out.push(NO_MEMORY_RULES_FLAG.into());
    }
    if strip_mod_profile && !out.iter().any(|arg| arg == NO_MOD_PROFILE_FLAG) {
        out.push(NO_MOD_PROFILE_FLAG.into());
    }
    if let Some(rom) = rom_override {
        out = without_option(&out, "--home-action");
        out = without_option(&out, HOME_NOTICE_FLAG);
        out.retain(|arg| arg != RETURN_TO_HOME_FLAG);
        if rom_changed {
            out = without_option(&out, "--expected-rom-sha256");
        }
        out.push(OsString::from("--rom"));
        out.push(rom.as_os_str().to_os_string());
    }
    out
}

/// Construct the argv list for returning cleanly from a running game to Home,
/// stripping game/match flags while preserving profile, player, config, and
/// renderer flags, and optionally attaching a calm `--home-notice` banner.
pub fn build_return_to_home_argv(
    current_args: &[OsString],
    notice: Option<&str>,
) -> Vec<OsString> {
    let normalized = crate::cli::play_args(current_args.to_vec());
    let mut argv = normalized;
    for opt in [
        "--rom",
        "--expected-rom-sha256",
        "--patch",
        "--memory-rules",
        "--mod-profile",
        APPROVED_MOD_RECEIPT_FLAG,
        "--home-action",
        HOME_NOTICE_FLAG,
        HOME_EXE_FLAG,
        "--room-invite",
        "--room-link",
        "--boot-context",
        "--netplay-role",
        "--netplay-bind",
        "--netplay-peer",
        "--netplay-session",
        "--netplay-delay",
        "--netplay-ports",
        "--netplay-soak-fields",
    ] {
        argv = without_option(&argv, opt);
    }
    argv.retain(|arg| {
        !matches!(
            arg.to_str(),
            Some(
                PLAYERS_GAME_FLAG
                    | DIRECT_PLAY_FLAG
                    | NO_BUILD_FIRST_FLAG
                    | NO_PATCH_FLAG
                    | NO_MEMORY_RULES_FLAG
                    | NO_MOD_PROFILE_FLAG
                    | "--build-first"
                    | "--no-native"
                    | "--no-launcher"
                    | "--standalone"
                    | "--settings"
                    | "--demo"
                    | "--finish-native-build"
                    | "--trial-start"
                    | RETURN_TO_HOME_FLAG
            )
        ) && !crate::cli::is_room_deep_link_arg(arg)
    });
    argv.push(OsString::from(RETURN_TO_HOME_FLAG));
    if let Some(text) = notice.map(str::trim).filter(|text| !text.is_empty()) {
        argv.push(OsString::from(format!("{HOME_NOTICE_FLAG}={text}")));
    }
    argv
}

/// Compiled-in binary identity marker present in genuine `fn64` shell binaries
/// so an unrelated executable or script renamed to `fn64` / `fn64.exe` cannot
/// pass `--home-exe` validation.
#[used]
static HOME_SHELL_BINARY_MARKER: [u8; 32] = *b"fn64.shell.home-exe.trust.v1\0\0\0\0";

const HOME_SHELL_RECORD_FILE: &str = "home-shell.json";
const HOME_SHELL_LOCK_FILE: &str = "home-shell.lock";
const MAX_HOME_SHELL_RECORD_BYTES: u64 = 64 * 1024;
const MAX_RECORDED_HOME_SHELLS: usize = 16;
const MAX_PE_HEADER_OFFSET: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RecordedHomeShell {
    path: PathBuf,
    size: u64,
    sha256: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RecordedHomeShellStore {
    shells: Vec<RecordedHomeShell>,
}

#[cfg(any(windows, test))]
fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            let b = rest.as_bytes();
            if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

fn normalize_canonical_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        strip_windows_verbatim_prefix(path)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

fn is_expected_home_exe_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    #[cfg(windows)]
    {
        name.eq_ignore_ascii_case("fn64.exe")
    }
    #[cfg(not(windows))]
    {
        name == "fn64"
    }
}

#[cfg(any(target_os = "macos", test))]
fn has_macho_magic(header: &[u8]) -> bool {
    if header.len() < 4 {
        return false;
    }
    matches!(
        [header[0], header[1], header[2], header[3]],
        [0xFE, 0xED, 0xFA, 0xCE]
            | [0xCE, 0xFA, 0xED, 0xFE]
            | [0xFE, 0xED, 0xFA, 0xCF]
            | [0xCF, 0xFA, 0xED, 0xFE]
            | [0xCA, 0xFE, 0xBA, 0xBE]
            | [0xBE, 0xBA, 0xFE, 0xCA]
            | [0xCA, 0xFE, 0xBA, 0xBF]
            | [0xBF, 0xBA, 0xFE, 0xCA]
    )
}

#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn has_elf_magic(header: &[u8]) -> bool {
    header.len() >= 4 && &header[..4] == b"\x7fELF"
}

#[cfg(any(windows, test))]
fn has_pe_magic(file: &mut std::fs::File) -> io::Result<bool> {
    use std::io::Seek as _;
    let mut dos = [0u8; 64];
    file.seek(io::SeekFrom::Start(0))?;
    if file.read_exact(&mut dos).is_err() {
        return Ok(false);
    }
    if &dos[..2] != b"MZ" {
        return Ok(false);
    }
    let pe_offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]) as u64;
    if pe_offset < 64 || pe_offset > MAX_PE_HEADER_OFFSET {
        return Ok(false);
    }
    let mut pe_sig = [0u8; 4];
    file.seek(io::SeekFrom::Start(pe_offset))?;
    if file.read_exact(&mut pe_sig).is_err() {
        return Ok(false);
    }
    Ok(&pe_sig == b"PE\0\0")
}

fn has_native_executable_magic(path: &Path) -> io::Result<bool> {
    let mut file = std::fs::File::open(path)?;
    #[cfg(windows)]
    {
        has_pe_magic(&mut file)
    }
    #[cfg(target_os = "macos")]
    {
        let mut header = [0u8; 4];
        if file.read_exact(&mut header).is_err() {
            return Ok(false);
        }
        Ok(has_macho_magic(&header))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut header = [0u8; 4];
        if file.read_exact(&mut header).is_err() {
            return Ok(false);
        }
        Ok(has_elf_magic(&header))
    }
}

fn has_fn64_shell_marker(path: &Path) -> io::Result<bool> {
    let needle = &HOME_SHELL_BINARY_MARKER[..28];
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 64 * 1024];
    let overlap = needle.len() - 1;
    let mut carry = 0usize;
    loop {
        let n = file.read(&mut buf[carry..])?;
        if n == 0 {
            return Ok(false);
        }
        let total = carry + n;
        if buf[..total].windows(needle.len()).any(|w| w == needle) {
            return Ok(true);
        }
        if total >= overlap {
            buf.copy_within(total - overlap..total, 0);
            carry = overlap;
        } else {
            carry = total;
        }
    }
}

fn sha256_file(path: &Path) -> io::Result<String> {
    use sha2::Digest as _;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn household_data_dir_from_args(args: &[OsString]) -> Option<PathBuf> {
    let profile_dir = existing_option_arg(args, "--profile-dir").map(PathBuf::from);
    let paths = crate::profile_paths::ProfilePaths::resolve(profile_dir.as_deref());
    paths.aot_cache_dir().parent().map(Path::to_path_buf)
}

fn validate_home_shell_lock_metadata(
    lock_path: &Path,
    meta: &std::fs::Metadata,
) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "home-shell lock path must not be a reparse point: {}",
                    lock_path.display()
                ),
            ));
        }
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "home-shell lock path must be a regular file: {}",
                lock_path.display()
            ),
        ));
    }
    Ok(())
}

fn open_home_shell_lock_file(lock_path: &Path, create_writable: bool) -> io::Result<std::fs::File> {
    if let Ok(meta) = std::fs::symlink_metadata(lock_path) {
        validate_home_shell_lock_metadata(lock_path, &meta)?;
    }
    let mut options = std::fs::File::options();
    options.read(true);
    if create_writable {
        options.create(true).truncate(false).write(true);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    let lock_file = options.open(lock_path)?;
    validate_home_shell_lock_metadata(lock_path, &lock_file.metadata()?)?;
    Ok(lock_file)
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
fn lock_home_shell_store_exclusive(data_dir: &Path) -> io::Result<std::fs::File> {
    std::fs::create_dir_all(data_dir)?;
    let lock_file = open_home_shell_lock_file(&data_dir.join(HOME_SHELL_LOCK_FILE), true)?;
    lock_file.lock()?;
    Ok(lock_file)
}

/// Acquire a shared advisory lock on `<data_dir>/home-shell.lock` for reading
/// `home-shell.json`. Returns `Ok(None)` without creating any directories or
/// files when neither `home-shell.lock` nor `home-shell.json` exists.
fn lock_home_shell_store_shared(data_dir: &Path) -> io::Result<Option<std::fs::File>> {
    let lock_path = data_dir.join(HOME_SHELL_LOCK_FILE);
    match std::fs::symlink_metadata(&lock_path) {
        Ok(meta) => {
            validate_home_shell_lock_metadata(&lock_path, &meta)?;
            let lock_file = open_home_shell_lock_file(&lock_path, false)?;
            lock_file.lock_shared()?;
            Ok(Some(lock_file))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let record_path = data_dir.join(HOME_SHELL_RECORD_FILE);
            match std::fs::symlink_metadata(&record_path) {
                Ok(_) => {
                    // Legacy store where `home-shell.json` exists without
                    // `home-shell.lock`: create the lockfile so readers and
                    // concurrent writers still coordinate cleanly.
                    let lock_file = open_home_shell_lock_file(&lock_path, true)?;
                    lock_file.lock_shared()?;
                    Ok(Some(lock_file))
                }
                Err(rec_err) if rec_err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(rec_err) => Err(rec_err),
            }
        }
        Err(err) => Err(err),
    }
}

/// Read and parse `<data_dir>/home-shell.json`. Caller MUST already hold a
/// shared or exclusive advisory lock on `<data_dir>/home-shell.lock`.
fn read_recorded_home_shells_unlocked(data_dir: &Path) -> Vec<RecordedHomeShell> {
    let record_path = data_dir.join(HOME_SHELL_RECORD_FILE);
    let Ok(record_meta) = std::fs::symlink_metadata(&record_path) else {
        return Vec::new();
    };
    if !record_meta.is_file() || record_meta.len() > MAX_HOME_SHELL_RECORD_BYTES {
        return Vec::new();
    }
    let Ok(bytes) = std::fs::read(&record_path) else {
        return Vec::new();
    };
    let mut shells = if let Ok(store) = serde_json::from_slice::<RecordedHomeShellStore>(&bytes) {
        store.shells
    } else if let Ok(single) = serde_json::from_slice::<RecordedHomeShell>(&bytes) {
        vec![single]
    } else {
        return Vec::new();
    };
    shells.truncate(MAX_RECORDED_HOME_SHELLS);
    shells
}

fn read_recorded_home_shells_locked(data_dir: &Path) -> io::Result<Vec<RecordedHomeShell>> {
    // Interleaving closed: on Windows, `tempfile::NamedTempFile::persist` uses
    // `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`, which can fail with a sharing
    // violation if a returning native game holds `home-shell.json` open for
    // reading while another installation persists a new trust store. Holding a
    // shared advisory lock on `home-shell.lock` across the read/parse prevents
    // reader/writer overlap while allowing concurrent readers.
    let Some(_lock) = lock_home_shell_store_shared(data_dir)? else {
        return Ok(Vec::new());
    };
    let shells = read_recorded_home_shells_unlocked(data_dir);
    drop(_lock);
    Ok(shells)
}

#[cfg(test)]
fn read_recorded_home_shells(data_dir: &Path) -> Vec<RecordedHomeShell> {
    read_recorded_home_shells_locked(data_dir).unwrap_or_default()
}

/// Perform the unlocked read -> merge/dedupe/cap(16) -> exclusive temp write ->
/// atomic rename transaction for `<data_dir>/home-shell.json`. Caller MUST hold
/// the exclusive advisory lock on `<data_dir>/home-shell.lock`.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
fn persist_recorded_home_shells_locked(
    data_dir: &Path,
    canonical: PathBuf,
    size: u64,
    sha256: String,
) -> io::Result<()> {
    let mut shells = read_recorded_home_shells_unlocked(data_dir);
    shells.retain(|entry| {
        std::fs::canonicalize(&entry.path)
            .ok()
            .map(normalize_canonical_path)
            .as_deref()
            .unwrap_or(&entry.path)
            != canonical.as_path()
    });
    shells.insert(
        0,
        RecordedHomeShell {
            path: canonical,
            size,
            sha256,
        },
    );
    shells.truncate(MAX_RECORDED_HOME_SHELLS);
    let store = RecordedHomeShellStore { shells };
    let bytes = serde_json::to_vec_pretty(&store).map_err(io::Error::other)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".home-shell.")
        .suffix(".tmp")
        .tempfile_in(data_dir)?;
    temp.write_all(&bytes)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    let target = data_dir.join(HOME_SHELL_RECORD_FILE);
    temp.persist(&target).map_err(|err| err.error)?;
    Ok(())
}

/// Record the installed `fn64` shell binary in `<household_data_dir>/home-shell.json`
/// before handing off execution to a per-game native AOT child so Return to
/// Library can verify the parent shell against a profile-owned trust record.
///
/// Entries are keyed by canonical path and bounded to the 16 most recently
/// recorded installations so concurrent `fn64` installs sharing a household
/// data directory never invalidate each other.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn record_home_shell(
    paths: &crate::profile_paths::ProfilePaths,
    current_exe: &Path,
) -> io::Result<()> {
    let canonical = validate_home_exe_binary(current_exe)?;
    let meta = std::fs::metadata(&canonical)?;
    let sha256 = sha256_file(&canonical)?;
    let aot_cache_dir = paths.aot_cache_dir();
    let data_dir = aot_cache_dir.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "cannot resolve household data directory for home-shell record",
        )
    })?;
    // Interleaving closed: two concurrent fn64 launches sharing the same
    // household data directory reading `home-shell.json` before either renames
    // its temp file (lost update), or a validator reading `home-shell.json` on
    // Windows while another process calls `MoveFileExW` (sharing violation).
    // Holding an exclusive advisory lock on `home-shell.lock` across read ->
    // merge/dedupe/cap -> exclusive temp write -> atomic rename serializes all
    // writers against both other writers and shared-locked validator readers.
    let _lock = lock_home_shell_store_exclusive(data_dir)?;
    persist_recorded_home_shells_locked(data_dir, canonical, meta.len(), sha256)?;
    drop(_lock);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedHomeShellMatch {
    Matched,
    NotRecorded,
    SizeMismatch,
    Sha256Mismatch,
}

fn check_recorded_home_shell(
    data_dir: &Path,
    canonical: &Path,
    meta: &std::fs::Metadata,
) -> io::Result<RecordedHomeShellMatch> {
    let shells = read_recorded_home_shells_locked(data_dir)?;
    let Some(recorded) = shells.into_iter().find(|entry| {
        std::fs::canonicalize(&entry.path)
            .ok()
            .map(normalize_canonical_path)
            .is_some_and(|recorded_canonical| recorded_canonical == canonical)
    }) else {
        return Ok(RecordedHomeShellMatch::NotRecorded);
    };
    if recorded.size != meta.len() {
        return Ok(RecordedHomeShellMatch::SizeMismatch);
    }
    let actual = sha256_file(canonical)?;
    if actual == recorded.sha256 {
        Ok(RecordedHomeShellMatch::Matched)
    } else {
        Ok(RecordedHomeShellMatch::Sha256Mismatch)
    }
}

fn verify_trusted_home_exe_origin(
    canonical: &Path,
    meta: &std::fs::Metadata,
    current_exe: Option<&Path>,
    data_dir: Option<&Path>,
) -> io::Result<()> {
    if let Some(exe) = current_exe {
        if let Ok(exe_canonical) = std::fs::canonicalize(exe) {
            if normalize_canonical_path(exe_canonical) == canonical {
                return Ok(());
            }
        }
    }
    match data_dir
        .map(|dir| check_recorded_home_shell(dir, canonical, meta))
        .transpose()?
    {
        Some(RecordedHomeShellMatch::Matched) => Ok(()),
        Some(RecordedHomeShellMatch::Sha256Mismatch) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "home executable SHA-256 mismatch against recorded fn64 installation: {}",
                canonical.display()
            ),
        )),
        Some(RecordedHomeShellMatch::SizeMismatch) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "home executable size mismatch against recorded fn64 installation: {}",
                canonical.display()
            ),
        )),
        Some(RecordedHomeShellMatch::NotRecorded) | None => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "home executable is outside any trusted fn64 installation: {}",
                canonical.display()
            ),
        )),
    }
}

/// Fail-closed binary validation for a parent `fn64` shell executable: checks
/// path hygiene, regular file, executable permissions (Unix), canonical `fn64`
/// / `fn64.exe` filename, host-native Mach-O/ELF/PE executable header magic
/// (rejecting `#!` scripts), and fn64's compiled-in shell identity marker.
fn validate_home_exe_binary(candidate: &Path) -> io::Result<PathBuf> {
    if candidate.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "home executable path is empty",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if candidate.as_os_str().as_bytes().contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "home executable path contains interior NUL byte",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        if candidate.as_os_str().encode_wide().any(|unit| unit == 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "home executable path contains interior NUL byte",
            ));
        }
    }
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "home executable path must be an absolute normalized path: {}",
                candidate.display()
            ),
        ));
    }
    let canonical = normalize_canonical_path(std::fs::canonicalize(candidate)?);
    let meta = std::fs::metadata(&canonical)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "home executable is not a regular file: {}",
                canonical.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o111 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("home executable is not executable: {}", canonical.display()),
            ));
        }
        if mode & 0o002 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "home executable must not be world-writable: {}",
                    canonical.display()
                ),
            ));
        }
    }
    if !is_expected_home_exe_name(&canonical) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "home executable must be the fn64 shell binary: {}",
                canonical.display()
            ),
        ));
    }
    if !has_native_executable_magic(&canonical)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "home executable is not a native binary: {}",
                canonical.display()
            ),
        ));
    }
    if !has_fn64_shell_marker(&canonical)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "home executable is not a recognized fn64 shell binary: {}",
                canonical.display()
            ),
        ));
    }
    Ok(canonical)
}

/// Fail-closed validation for a parent `fn64` shell executable path passed via
/// `--home-exe`: requires a verified native `fn64` binary anchored strictly to
/// either `current_exe` or a matching path + size + SHA-256 entry in the
/// household's `home-shell.json` trust store.
pub(crate) fn validate_home_exe(
    candidate: &Path,
    current_exe: Option<&Path>,
    data_dir: Option<&Path>,
) -> io::Result<PathBuf> {
    let canonical = validate_home_exe_binary(candidate)?;
    let meta = std::fs::metadata(&canonical)?;
    verify_trusted_home_exe_origin(&canonical, &meta, current_exe, data_dir)?;
    Ok(canonical)
}

/// Resolve the `fn64` shell executable to relaunch when returning to Home.
///
/// When `--home-exe` was supplied, it is validated fail-closed (never silently
/// ignored). When absent, unlinked/runtime-ROM shells fall back to
/// `current_exe`, while statically linked single-title builds (`game_linked`)
/// fail closed instead of re-launching themselves.
pub(crate) fn resolve_home_exe_from_args(
    current_args: &[OsString],
    current_exe: Option<&Path>,
    game_linked: bool,
) -> io::Result<PathBuf> {
    resolve_home_exe_from_args_in(
        current_args,
        current_exe,
        household_data_dir_from_args(current_args).as_deref(),
        game_linked,
    )
}

pub(crate) fn resolve_home_exe_from_args_in(
    current_args: &[OsString],
    current_exe: Option<&Path>,
    data_dir: Option<&Path>,
    game_linked: bool,
) -> io::Result<PathBuf> {
    if let Some(raw) = existing_option_arg(current_args, HOME_EXE_FLAG) {
        return validate_home_exe(Path::new(&raw), current_exe, data_dir);
    }
    if game_linked {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no parent fn64 shell executable was provided",
        ));
    }
    current_exe.map(Path::to_path_buf).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "cannot locate current fn64 executable",
        )
    })
}

/// Whether the process received an explicit `--home-exe` handoff from a parent
/// `fn64` shell.
pub fn has_explicit_home_exe() -> bool {
    let current_args: Vec<OsString> = std::env::args_os().collect();
    existing_option_arg(&current_args, HOME_EXE_FLAG).is_some()
}

/// Preferred `fn64` shell executable for detached shell helpers (such as
/// `--finish-native-build`): uses the validated parent shell when running inside
/// a per-game native AOT binary, falling back to `current_exe`.
#[cfg(not(fn64_game_linked))]
pub fn preferred_shell_exe() -> io::Result<PathBuf> {
    let current_args: Vec<OsString> = std::env::args_os().collect();
    let current_exe = std::env::current_exe().ok();
    resolve_home_exe_from_args(&current_args, current_exe.as_deref(), false)
}

fn is_native_game_binary() -> bool {
    #[cfg(fn64_game_linked)]
    {
        true
    }
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    {
        crate::native_program::installed().is_some()
    }
    #[cfg(all(not(fn64_runtime_rom), not(fn64_game_linked)))]
    {
        false
    }
}

/// Attach `--home-exe <parent>` when transitioning from the installed `fn64`
/// shell to a different executable (such as a per-game native AOT binary),
/// preserving any existing `--home-exe` across multi-hop native switches.
fn attach_home_exe(
    mut argv: Vec<OsString>,
    current_exe: Option<&Path>,
    target_exe: &Path,
    is_native_game_binary: bool,
) -> Vec<OsString> {
    if existing_option_arg(&argv, HOME_EXE_FLAG).is_some() || is_native_game_binary {
        return argv;
    }
    let Some(parent) = current_exe else {
        return argv;
    };
    let Ok(valid_parent) = validate_home_exe_binary(parent) else {
        return argv;
    };
    let target_canonical = std::fs::canonicalize(target_exe)
        .ok()
        .map(normalize_canonical_path);
    let same_target = target_canonical.as_deref().unwrap_or(target_exe) == valid_parent.as_path();
    if !same_target {
        argv.push(OsString::from(HOME_EXE_FLAG));
        argv.push(valid_parent.into_os_string());
    }
    argv
}

/// Relaunch Home after switching the active household player profile,
/// stripping any prior `--player-id` so Home loads the newly selected player.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn switch_home_player() -> io::Error {
    match std::env::current_exe() {
        Ok(exe) => {
            let current_args = crate::cli::play_args(std::env::args_os().collect());
            let current_args = without_option(&current_args, "--player-id");
            let mut argv = build_relaunch_argv(&current_args, None);
            if argv.is_empty() {
                argv.push(exe.as_os_str().to_os_string());
            } else {
                argv[0] = exe.as_os_str().to_os_string();
            }
            exec_args(&exe, argv)
        }
        Err(error) => error,
    }
}

/// Relaunch into the Home window with an optional calm notice banner.
pub fn return_to_home(notice: Option<&str>) -> io::Error {
    let current_args: Vec<OsString> = std::env::args_os().collect();
    let current_exe = std::env::current_exe().ok();
    let exe = match resolve_home_exe_from_args(
        &current_args,
        current_exe.as_deref(),
        cfg!(fn64_game_linked),
    ) {
        Ok(exe) => exe,
        Err(error) => return error,
    };
    let mut argv = build_return_to_home_argv(&current_args, notice);
    if argv.is_empty() {
        argv.push(exe.as_os_str().to_os_string());
    } else {
        argv[0] = exe.as_os_str().to_os_string();
    }
    exec_args(&exe, argv)
}

/// `args` without `option` and its value, in either spelling.
pub fn without_option(args: &[OsString], option: &str) -> Vec<OsString> {
    let joined = format!("{option}=");
    let mut kept = Vec::with_capacity(args.len());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == option {
            args.next();
        } else if !arg.to_str().is_some_and(|arg| arg.starts_with(&joined)) {
            kept.push(arg.clone());
        }
    }
    kept
}

/// Marks a game the player started in the app, so it may start with that
/// player's defaults, and never makes a saves folder. Scripts start games
/// without it and keep the plain ones.
pub const PLAYERS_GAME_FLAG: &str = "--players-game";
pub const DIRECT_PLAY_FLAG: &str = "--direct-play";

/// The player does not wait for this game's native build. A restart of the
/// same game keeps it; another game is another question.
pub const NO_BUILD_FIRST_FLAG: &str = "--no-build-first";
const BUILD_FIRST_FLAG: &str = "--build-first";
const NO_LAUNCHER_FLAG: &str = "--no-launcher";

fn apply_build_first_flag(argv: &mut Vec<OsString>, build_first: bool) {
    if build_first {
        argv.retain(|arg| arg != NO_BUILD_FIRST_FLAG && arg != NO_LAUNCHER_FLAG);
    } else {
        argv.retain(|arg| {
            arg != BUILD_FIRST_FLAG && arg != NO_BUILD_FIRST_FLAG && arg != NO_LAUNCHER_FLAG
        });
        argv.push(NO_BUILD_FIRST_FLAG.into());
    }
}

/// Suppress any `patch` configured in `fn64.toml` when launching an unpatched
/// ROM (shelf pick, dropped ROM, or online room match).
pub const NO_PATCH_FLAG: &str = "--no-patch";

/// Strip any `--patch` and add `--no-patch` once so a non-patched relaunch
/// never inherits a `patch` configured in `fn64.toml`.
pub fn with_no_patch_flag(argv: Vec<OsString>) -> Vec<OsString> {
    let mut argv = without_option(&argv, "--patch");
    if !argv.iter().any(|arg| arg == NO_PATCH_FLAG) {
        argv.push(NO_PATCH_FLAG.into());
    }
    argv
}

/// Relaunch into a ROM the player picked on the shelf or dropped on a window.
pub fn start_players_game(rom: &VettedRom) -> io::Error {
    start_from_home(
        &rom.path,
        &rom.sha256,
        StartedBy::Player,
        true,
        None,
        crate::cli::HomeAction::ColdBoot,
    )
}

/// Who started a game, and so what its relaunch looks like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartedBy {
    /// Picked in the window.
    Player,
    /// Named by `--rom`, whose other options stay as they are.
    CommandLine,
}

/// Build the argv for relaunching into an unpatched ROM from the home window
/// or a dropped ROM: replaces `--rom`, strips `--patch`, and adds `--no-patch`
/// so a `patch` configured in `fn64.toml` never leaks onto the new game.
pub fn build_unpatched_home_argv(
    current_args: &[OsString],
    rom: &Path,
    started_by: StartedBy,
    build_first: bool,
) -> Vec<OsString> {
    let args = build_relaunch_argv(current_args, Some(rom));
    let args = with_no_patch_flag(args);
    home_argv(args, started_by, build_first)
}

/// Relaunch into a ROM from the home window (stripping any stale `--patch`
/// and passing `--no-patch` so `fn64.toml` `patch` cannot leak onto it).
fn home_args(player: Option<&str>) -> Vec<OsString> {
    let args = crate::cli::play_args(std::env::args_os().collect());
    match player {
        Some(id) => with_player_id(&args, id),
        None => args,
    }
}

pub fn with_player_id(args: &[OsString], id: &str) -> Vec<OsString> {
    let mut args = without_option(args, "--player-id");
    args.extend(["--player-id".into(), id.into()]);
    args
}

pub fn start_from_home(
    rom: &Path,
    sha256: &str,
    started_by: StartedBy,
    build_first: bool,
    player: Option<&str>,
    action: crate::cli::HomeAction,
) -> io::Error {
    match std::env::current_exe() {
        Ok(exe) => {
            let current_args = home_args(player);
            let mut argv = build_unpatched_home_argv(&current_args, rom, started_by, build_first);
            argv = without_option(&argv, "--expected-rom-sha256");
            argv.extend(["--expected-rom-sha256".into(), sha256.into()]);
            use clap::ValueEnum;
            argv.extend([
                "--home-action".into(),
                action.to_possible_value().unwrap().get_name().into(),
            ]);
            if argv.is_empty() {
                argv.push(exe.as_os_str().to_os_string());
            } else {
                argv[0] = exe.as_os_str().to_os_string();
            }
            exec_args(&exe, argv)
        }
        Err(error) => error,
    }
}

/// Construct the argv list for launching a soft-patched ROM: replaces `--rom`
/// and `--patch`, strips any prior `--no-patch` and `--memory-rules`, emits
/// `--no-memory-rules` and `--no-mod-profile` so `fn64.toml` rules/profiles
/// cannot leak into a home-launched patched ROM, and strips any stale
/// `--netplay-*` options. Native AOT selection runs against the post-patch
/// effective ROM SHA-256.
pub fn build_patched_relaunch_argv(
    current_args: &[OsString],
    rom: &Path,
    patch: &Path,
) -> Vec<OsString> {
    let mut argv = build_relaunch_argv(current_args, Some(rom));
    argv = without_option(&argv, "--patch");
    argv.retain(|arg| arg != NO_PATCH_FLAG);
    argv = without_memory_rules(argv);
    argv = without_mod_profile(argv);
    for opt in [
        "--netplay-role",
        "--netplay-bind",
        "--netplay-peer",
        "--netplay-session",
        "--netplay-delay",
        "--netplay-ports",
        "--netplay-soak-fields",
    ] {
        argv = without_option(&argv, opt);
    }
    argv.push(OsString::from("--patch"));
    argv.push(patch.as_os_str().to_os_string());
    argv
}

/// Construct the home-relaunch argv for a soft-patched ROM, preserving
/// `build_first` (`--no-build-first` when `false` so "Play on Dynamic" or a
/// failed build never loops back into build-first).
pub fn build_patched_home_argv(
    current_args: &[OsString],
    rom: &Path,
    patch: &Path,
    started_by: StartedBy,
    build_first: bool,
) -> Vec<OsString> {
    let mut argv = build_patched_relaunch_argv(current_args, rom, patch);
    apply_build_first_flag(&mut argv, build_first);
    match started_by {
        StartedBy::Player => with_players_game_flag(argv),
        StartedBy::CommandLine => argv,
    }
}

/// Relaunch into a soft-patched ROM from the home window.
pub fn start_patched_from_home(
    rom: &Path,
    patch: &Path,
    started_by: StartedBy,
    build_first: bool,
    player: Option<&str>,
) -> io::Error {
    match std::env::current_exe() {
        Ok(exe) => {
            let current_args = home_args(player);
            let mut argv =
                build_patched_home_argv(&current_args, rom, patch, started_by, build_first);
            if argv.is_empty() {
                argv.push(exe.as_os_str().to_os_string());
            } else {
                argv[0] = exe.as_os_str().to_os_string();
            }
            exec_args(&exe, argv)
        }
        Err(error) => error,
    }
}

/// Construct the argv list for launching an approved mod profile from the home
/// window: passes absolute base ROM and profile paths, internal
/// `--approved-mod-receipt <R>`, `--no-patch --no-memory-rules`, and strips
/// netplay/room/build-worker flags (preserving `--no-build-first`). Native AOT
/// selection runs against the post-patch effective ROM SHA-256 and verifies
/// `<R>` before executing.
pub fn build_mod_profile_relaunch_argv(
    current_args: &[OsString],
    rom: &Path,
    profile: &Path,
    approved_receipt_hex: &str,
) -> Vec<OsString> {
    let mut argv = build_relaunch_argv(current_args, Some(rom));
    argv = without_option(&argv, "--mod-profile");
    argv = without_option(&argv, APPROVED_MOD_RECEIPT_FLAG);
    argv.retain(|arg| {
        arg != NO_MOD_PROFILE_FLAG
            && arg != "--finish-native-build"
            && arg != "--trial-start"
            && arg != "--build-first"
    });
    argv = with_no_patch_flag(argv);
    argv = without_memory_rules(argv);
    for opt in [
        "--boot-context",
        "--room-link",
        "--netplay-role",
        "--netplay-bind",
        "--netplay-peer",
        "--netplay-session",
        "--netplay-delay",
        "--netplay-ports",
        "--netplay-soak-fields",
    ] {
        argv = without_option(&argv, opt);
    }
    argv.push(OsString::from("--mod-profile"));
    argv.push(profile.as_os_str().to_os_string());
    argv.push(OsString::from(APPROVED_MOD_RECEIPT_FLAG));
    argv.push(OsString::from(approved_receipt_hex));
    argv
}

/// Construct the home-relaunch argv for an approved mod profile, preserving
/// `build_first` (`--no-build-first` when `false` so "Play on Dynamic" or a
/// failed build never loops back into build-first).
pub fn build_mod_profile_home_argv(
    current_args: &[OsString],
    rom: &Path,
    profile: &Path,
    approved_receipt_hex: &str,
    started_by: StartedBy,
    build_first: bool,
) -> Vec<OsString> {
    let mut argv =
        build_mod_profile_relaunch_argv(current_args, rom, profile, approved_receipt_hex);
    apply_build_first_flag(&mut argv, build_first);
    match started_by {
        StartedBy::Player => with_players_game_flag(argv),
        StartedBy::CommandLine => argv,
    }
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
fn build_exec_with_approved_mod_receipt_argv(
    current_args: &[OsString],
    current_exe: Option<&Path>,
    program: &Path,
    is_native_game_binary: bool,
    receipt_hex: &str,
) -> Vec<OsString> {
    let normalized = crate::cli::play_args(current_args.to_vec());
    let mut argv = without_option(&normalized, APPROVED_MOD_RECEIPT_FLAG);
    if argv.is_empty() {
        argv.push(program.as_os_str().to_os_string());
    } else {
        argv[0] = program.as_os_str().to_os_string();
    }
    argv.push(OsString::from(APPROVED_MOD_RECEIPT_FLAG));
    argv.push(OsString::from(receipt_hex));
    attach_home_exe(argv, current_exe, program, is_native_game_binary)
}

/// Exec into a native binary with `--approved-mod-receipt <receipt_hex>` pinned
/// in argv (replacing any prior value) so the exec'd native runner verifies the
/// exact approved mod-profile receipt before executing.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn exec_with_approved_mod_receipt(program: &Path, receipt_hex: &str) -> io::Error {
    let current_args: Vec<OsString> = std::env::args_os().collect();
    let current_exe = std::env::current_exe().ok();
    let argv = build_exec_with_approved_mod_receipt_argv(
        &current_args,
        current_exe.as_deref(),
        program,
        is_native_game_binary(),
        receipt_hex,
    );
    exec_args(program, argv)
}

/// Relaunch into an approved mod profile from the home window.
pub fn start_mod_profile_from_home(
    rom: &Path,
    profile: &Path,
    approved_receipt_hex: &str,
    started_by: StartedBy,
    build_first: bool,
    player: Option<&str>,
) -> io::Error {
    match std::env::current_exe() {
        Ok(exe) => {
            let current_args = home_args(player);
            let mut argv = build_mod_profile_home_argv(
                &current_args,
                rom,
                profile,
                approved_receipt_hex,
                started_by,
                build_first,
            );
            if argv.is_empty() {
                argv.push(exe.as_os_str().to_os_string());
            } else {
                argv[0] = exe.as_os_str().to_os_string();
            }
            exec_args(&exe, argv)
        }
        Err(error) => error,
    }
}

fn home_argv(mut argv: Vec<OsString>, started_by: StartedBy, build_first: bool) -> Vec<OsString> {
    apply_build_first_flag(&mut argv, build_first);
    let argv = without_memory_rules(argv);
    let argv = without_mod_profile(argv);
    match started_by {
        StartedBy::Player => with_players_game_flag(argv),
        StartedBy::CommandLine => argv,
    }
}

pub fn with_players_game_flag(mut argv: Vec<OsString>) -> Vec<OsString> {
    argv.retain(|arg| arg != DIRECT_PLAY_FLAG);
    if !argv.iter().any(|arg| arg == PLAYERS_GAME_FLAG) {
        argv.push(PLAYERS_GAME_FLAG.into());
    }
    argv
}

/// Relaunch and room runners must not inherit a file dialog's temporary cwd.
pub fn child_command(exe: &Path, args: &[OsString]) -> std::process::Command {
    let mut child = std::process::Command::new(exe);
    child.args(args);
    #[cfg(windows)]
    child.current_dir(crate::windows_startup::launch_dir());
    child
}

/// Replace the current process image with a fresh invocation of the current
/// executable (optionally supplying `--rom <path>`). See [`exec`].
pub fn relaunch_process(rom_override: Option<&Path>) -> io::Error {
    match std::env::current_exe() {
        Ok(exe) => exec(&exe, rom_override),
        Err(error) => error,
    }
}

/// Replace the current process image with `exe`, keeping this process's
/// arguments apart from `--rom`.
///
/// Only returns on failure (on Unix `execv` replaces the process image in
/// place; on Windows the spawned child takes over and this process exits 0).
pub fn exec(exe: &Path, rom_override: Option<&Path>) -> io::Error {
    exec_args(exe, relaunch_args(exe, rom_override))
}

fn build_exec_argv(
    current_args: &[OsString],
    current_exe: Option<&Path>,
    exe: &Path,
    is_native_game_binary: bool,
    rom_override: Option<&Path>,
) -> Vec<OsString> {
    let mut argv = build_relaunch_argv(current_args, rom_override);
    if argv.is_empty() {
        argv.push(exe.as_os_str().to_os_string());
    } else {
        argv[0] = exe.as_os_str().to_os_string();
    }
    attach_home_exe(argv, current_exe, exe, is_native_game_binary)
}

fn relaunch_args(exe: &Path, rom_override: Option<&Path>) -> Vec<OsString> {
    let current_args = crate::cli::play_args(std::env::args_os().collect());
    let current_exe = std::env::current_exe().ok();
    build_exec_argv(
        &current_args,
        current_exe.as_deref(),
        exe,
        is_native_game_binary(),
        rom_override,
    )
}

fn exec_args(exe: &Path, argv: Vec<OsString>) -> io::Error {
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let exe_c = match CString::new(exe.as_os_str().as_bytes()) {
            Ok(c) => c,
            Err(_) => {
                return io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "executable path contains interior NUL byte",
                );
            }
        };
        let mut c_args = Vec::with_capacity(argv.len());
        for arg in &argv {
            match CString::new(arg.as_os_str().as_bytes()) {
                Ok(c) => c_args.push(c),
                Err(_) => {
                    return io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "relaunch argument contains interior NUL byte",
                    );
                }
            }
        }
        let mut ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe {
            libc::execv(exe_c.as_ptr(), ptrs.as_ptr());
        }
        io::Error::last_os_error()
    }

    #[cfg(not(unix))]
    {
        match child_command(exe, &argv[1..]).spawn() {
            Ok(_) => std::process::exit(0),
            Err(err) => err,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn an_option_is_removed_in_both_spellings() {
        let args = os(&["--a", "1", "--b=2", "--bc", "--b", "3", "c"]);
        assert_eq!(without_option(&args, "--b"), os(&["--a", "1", "--bc", "c"]));
    }

    #[test]
    fn quick_launch_survives_engine_handoff_but_never_leaks_to_another_game() {
        let args = os(&[
            "fn64",
            "--rom",
            "/one.z64",
            "--player-id",
            "default",
            "--home-action",
            "quick-launch",
        ]);
        assert_eq!(build_relaunch_argv(&args, None), args);
        let switched = build_relaunch_argv(&args, Some(Path::new("/two.z64")));
        assert!(!switched
            .iter()
            .any(|a| a == "--home-action" || a == "quick-launch"));
        assert!(switched.iter().any(|a| a == "--player-id"));
    }

    #[test]
    fn a_picked_game_is_marked_once_and_a_restart_keeps_the_mark() {
        let shelf = os(&["/app/fn64", "--profile-dir", "/tmp/p1"]);
        let picked = with_players_game_flag(build_relaunch_argv(&shelf, Some(Path::new("/a.z64"))));
        assert_eq!(
            picked,
            os(&[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p1",
                "--rom",
                "/a.z64",
                "--players-game",
            ])
        );
        let next = with_players_game_flag(build_relaunch_argv(&picked, Some(Path::new("/b.z64"))));
        let marks = next.iter().filter(|arg| *arg == PLAYERS_GAME_FLAG).count();
        assert_eq!(marks, 1);

        assert_eq!(build_relaunch_argv(&picked, None), picked);
        let scripted = os(&["/app/fn64", "--rom", "/a.z64"]);
        assert_eq!(build_relaunch_argv(&scripted, None), scripted);
    }

    #[test]
    fn playing_without_waiting_is_for_one_game_and_its_restarts() {
        let shelf = os(&["/app/fn64", "--rom", "/a.z64"]);
        let now = home_argv(shelf.clone(), StartedBy::Player, false);
        assert_eq!(
            now,
            os(&[
                "/app/fn64",
                "--rom",
                "/a.z64",
                "--no-build-first",
                "--no-memory-rules",
                "--no-mod-profile",
                "--players-game"
            ])
        );
        assert_eq!(
            home_argv(now.clone(), StartedBy::Player, false).len(),
            now.len()
        );
        let restart = build_relaunch_argv(&now, Some(Path::new("/a.z64")));
        assert!(restart.iter().any(|arg| arg == NO_BUILD_FIRST_FLAG));
        let next = home_argv(now, StartedBy::Player, true);
        assert!(!next.iter().any(|arg| arg == NO_BUILD_FIRST_FLAG));

        // A script's launch stays non-player while still stripping memory rules and mod profiles.
        assert_eq!(
            home_argv(shelf.clone(), StartedBy::CommandLine, true),
            os(&[
                "/app/fn64",
                "--rom",
                "/a.z64",
                "--no-memory-rules",
                "--no-mod-profile"
            ])
        );
    }

    #[test]
    fn switching_roms_strips_patch_and_memory_rules_and_emits_no_flags() {
        let with_both = os(&[
            "/app/fn64",
            "--rom",
            "/a.z64",
            "--patch",
            "/patches/a.bps",
            "--memory-rules",
            "/rules/a.gs",
            "--render=wgpu",
        ]);
        // Same-ROM restart keeps explicit `--patch` and `--memory-rules`.
        let same_restart = build_relaunch_argv(&with_both, Some(Path::new("/a.z64")));
        assert!(same_restart.iter().any(|arg| arg == "--patch"));
        assert!(!same_restart.iter().any(|arg| arg == NO_PATCH_FLAG));
        assert!(same_restart.iter().any(|arg| arg == "--memory-rules"));
        assert!(!same_restart.iter().any(|arg| arg == NO_MEMORY_RULES_FLAG));

        // Switching to a different ROM strips both and emits both `--no-*` flags.
        let switched = build_relaunch_argv(&with_both, Some(Path::new("/b.z64")));
        assert!(!switched.iter().any(|arg| arg == "--patch" || arg == "/patches/a.bps"));
        assert!(switched.iter().any(|arg| arg == NO_PATCH_FLAG));
        assert!(!switched.iter().any(|arg| arg == "--memory-rules"));
        assert!(!switched.iter().any(|arg| arg == "/rules/a.gs"));
        assert!(switched.iter().any(|arg| arg == NO_MEMORY_RULES_FLAG));
        assert!(switched.ends_with(&os(&["--rom", "/b.z64"])));

        // Home/player launches always strip both `=` forms and emit both `--no-*` flags once.
        let eq_both = os(&[
            "/app/fn64",
            "--patch=/patches/a.ips",
            "--memory-rules=/rules/a.toml",
            "--rom",
            "/a.z64",
        ]);
        let home = build_unpatched_home_argv(
            &eq_both,
            Path::new("/b.z64"),
            StartedBy::Player,
            true,
        );
        assert!(!home
            .iter()
            .any(|arg| arg.to_str().is_some_and(|s| s.starts_with("--patch"))));
        assert!(!home
            .iter()
            .any(|arg| arg.to_str().is_some_and(|s| s.starts_with("--memory-rules"))));
        assert_eq!(home.iter().filter(|arg| *arg == NO_PATCH_FLAG).count(), 1);
        assert_eq!(
            home.iter().filter(|arg| *arg == NO_MEMORY_RULES_FLAG).count(),
            1
        );
    }

    #[test]
    fn implicit_rom_restart_preserves_cli_patch_without_no_patch() {
        // When the ROM came from `ROM`/`FN64_ROM`/`fn64.toml` rather than an
        // explicit CLI `--rom`, an in-game restart passing `Some(effective_rom)`
        // must preserve CLI `--patch` and must not emit `--no-patch`.
        let implicit_rom = os(&["fn64", "--patch", "mod.bps"]);
        let restarted = build_relaunch_argv(&implicit_rom, Some(Path::new("game.z64")));
        assert_eq!(
            restarted,
            os(&["fn64", "--patch", "mod.bps", "--rom", "game.z64"])
        );
        assert!(!restarted.iter().any(|arg| arg == NO_PATCH_FLAG));

        let implicit_rom_eq = os(&["fn64", "--patch=mod.bps"]);
        let restarted_eq = build_relaunch_argv(&implicit_rom_eq, Some(Path::new("game.z64")));
        assert_eq!(
            restarted_eq,
            os(&["fn64", "--patch=mod.bps", "--rom", "game.z64"])
        );
        assert!(!restarted_eq.iter().any(|arg| arg == NO_PATCH_FLAG));
    }

    #[test]
    fn build_relaunch_argv_replaces_existing_rom_and_preserves_other_flags() {
        let base = os(&[
            "/app/fn64",
            "--profile-dir",
            "/tmp/p1",
            "--rom",
            "/old/cart.v64",
            "--render=wgpu",
        ]);
        let next = build_relaunch_argv(&base, Some(Path::new("/tmp/p1/roms/abc.z64")));
        assert_eq!(
            next,
            os(&[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p1",
                "--render=wgpu",
                "--rom",
                "/tmp/p1/roms/abc.z64",
            ])
        );

        let eq_form = os(&["/app/fn64", "--rom=/old/cart.z64", "--settings"]);
        assert_eq!(
            build_relaunch_argv(&eq_form, Some(Path::new("/cache/abc.z64"))),
            os(&["/app/fn64", "--settings", "--rom", "/cache/abc.z64"])
        );

        // `None` preserves the ROM and settings (used for RestartNow).
        assert_eq!(build_relaunch_argv(&base, None), base);
        let once = os(&["/app/fn64", "--no-native", "--rom", "/a.z64"]);
        assert_eq!(
            build_relaunch_argv(&once, None),
            os(&["/app/fn64", "--rom", "/a.z64"])
        );
    }

    #[test]
    fn patched_relaunch_sets_rom_patch_and_strips_stale_flags() {
        let base = os(&[
            "/app/fn64",
            "--profile-dir",
            "/tmp/p1",
            "--rom",
            "/old.z64",
            "--no-patch",
            "--patch=/old.bps",
            "--memory-rules=/old.gs",
            "--netplay-role",
            "host",
        ]);
        let next = build_patched_relaunch_argv(&base, Path::new("/base.v64"), Path::new("/mod.bps"));
        assert_eq!(
            next,
            os(&[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p1",
                "--no-memory-rules",
                "--rom",
                "/base.v64",
                "--no-mod-profile",
                "--patch",
                "/mod.bps",
            ])
        );
        // Switching back to an unpatched ROM drops `--patch` and adds `--no-patch`,
        // `--no-memory-rules`, and `--no-mod-profile` once each so configured TOML values cannot leak.
        let unpatched =
            build_unpatched_home_argv(&next, Path::new("/clean.z64"), StartedBy::Player, true);
        assert!(!unpatched.iter().any(|arg| arg == "--patch" || arg == "/mod.bps"));
        assert_eq!(
            unpatched.iter().filter(|arg| *arg == NO_PATCH_FLAG).count(),
            1
        );
        assert_eq!(
            unpatched
                .iter()
                .filter(|arg| *arg == NO_MEMORY_RULES_FLAG)
                .count(),
            1
        );
        assert_eq!(
            unpatched
                .iter()
                .filter(|arg| *arg == NO_MOD_PROFILE_FLAG)
                .count(),
            1
        );
        // Switching again does not duplicate any `--no-*` flags.
        let unpatched2 =
            build_unpatched_home_argv(&unpatched, Path::new("/other.z64"), StartedBy::Player, true);
        assert_eq!(
            unpatched2.iter().filter(|arg| *arg == NO_PATCH_FLAG).count(),
            1
        );
        assert_eq!(
            unpatched2
                .iter()
                .filter(|arg| *arg == NO_MEMORY_RULES_FLAG)
                .count(),
            1
        );
        assert_eq!(
            unpatched2
                .iter()
                .filter(|arg| *arg == NO_MOD_PROFILE_FLAG)
                .count(),
            1
        );
    }

    #[test]
    fn mod_profile_relaunch_preserves_same_profile_and_strips_on_switches() {
        let receipt = "a".repeat(64);
        let base = os(&[
            "/app/fn64",
            "--profile-dir",
            "/tmp/p1",
            "--rom",
            "/old.z64",
            "--patch=/old.bps",
            "--memory-rules=/old.gs",
            "--no-mod-profile",
            "--finish-native-build",
            "--build-first",
            "--netplay-role",
            "host",
        ]);
        let launched = build_mod_profile_relaunch_argv(
            &base,
            Path::new("/source.z64"),
            Path::new("/mods/profile.toml"),
            &receipt,
        );
        assert_eq!(
            launched.iter().filter(|a| *a == "--mod-profile").count(),
            1
        );
        assert_eq!(
            launched.iter().filter(|a| *a == APPROVED_MOD_RECEIPT_FLAG).count(),
            1
        );
        assert_eq!(launched.iter().filter(|a| *a == NO_PATCH_FLAG).count(), 1);
        assert_eq!(
            launched.iter().filter(|a| *a == NO_MEMORY_RULES_FLAG).count(),
            1
        );
        assert!(!launched.iter().any(|a| a == "--no-native"));
        assert!(!launched.iter().any(|a| a == NO_MOD_PROFILE_FLAG));
        assert!(!launched.iter().any(|a| a == "--finish-native-build"));
        assert!(!launched.iter().any(|a| a == "--build-first"));
        assert!(!launched.iter().any(|a| a == "--netplay-role"));

        // Preserves `--no-build-first` when already set in argv.
        let with_nbf = os(&["/app/fn64", "--no-build-first", "--rom", "/source.z64"]);
        let preserved = build_mod_profile_relaunch_argv(
            &with_nbf,
            Path::new("/source.z64"),
            Path::new("/mods/profile.toml"),
            &receipt,
        );
        assert!(preserved.iter().any(|a| a == NO_BUILD_FIRST_FLAG));

        // Home launch helpers propagate `build_first == false` as `--no-build-first`
        // for both `--patch` and `--mod-profile` so "Play on Dynamic" / failed builds
        // never loop back into build-first.
        let patched_dyn = build_patched_home_argv(
            &os(&["/app/fn64"]),
            Path::new("/base.v64"),
            Path::new("/mod.bps"),
            StartedBy::CommandLine,
            false,
        );
        assert_eq!(
            patched_dyn
                .iter()
                .filter(|a| *a == NO_BUILD_FIRST_FLAG)
                .count(),
            1
        );
        let patched_wait = build_patched_home_argv(
            &patched_dyn,
            Path::new("/base.v64"),
            Path::new("/mod.bps"),
            StartedBy::CommandLine,
            true,
        );
        assert!(!patched_wait.iter().any(|a| a == NO_BUILD_FIRST_FLAG));

        let mod_dyn = build_mod_profile_home_argv(
            &os(&["/app/fn64"]),
            Path::new("/source.z64"),
            Path::new("/mods/profile.toml"),
            &receipt,
            StartedBy::Player,
            false,
        );
        assert_eq!(
            mod_dyn.iter().filter(|a| *a == NO_BUILD_FIRST_FLAG).count(),
            1
        );
        assert!(mod_dyn.iter().any(|a| a == PLAYERS_GAME_FLAG));
        let mod_wait = build_mod_profile_home_argv(
            &os(&["/app/fn64", NO_BUILD_FIRST_FLAG]),
            Path::new("/source.z64"),
            Path::new("/mods/profile.toml"),
            &receipt,
            StartedBy::CommandLine,
            true,
        );
        assert!(!mod_wait.iter().any(|a| a == NO_BUILD_FIRST_FLAG));
        assert!(!mod_wait.iter().any(|a| a == PLAYERS_GAME_FLAG));

        // Same-ROM restart preserves `--mod-profile` and `--approved-mod-receipt`
        // (both with explicit same path and with `None` for RestartNow).
        for restarted in [
            build_relaunch_argv(&launched, Some(Path::new("/source.z64"))),
            build_relaunch_argv(&launched, None),
        ] {
            assert_eq!(
                restarted.iter().filter(|a| *a == "--mod-profile").count(),
                1
            );
            assert_eq!(
                restarted
                    .iter()
                    .filter(|a| *a == APPROVED_MOD_RECEIPT_FLAG)
                    .count(),
                1
            );
            assert!(restarted.iter().any(|a| a == receipt.as_str()));
            assert!(!restarted.iter().any(|a| a == NO_MOD_PROFILE_FLAG));
        }

        // Switching to a different ROM strips both and emits `--no-mod-profile` once.
        let switched = build_relaunch_argv(&launched, Some(Path::new("/other.z64")));
        assert!(!switched
            .iter()
            .any(|a| a.to_str().is_some_and(|s| s.starts_with("--mod-profile"))));
        assert!(!switched
            .iter()
            .any(|a| a.to_str().is_some_and(|s| s.starts_with(APPROVED_MOD_RECEIPT_FLAG))));
        assert_eq!(
            switched.iter().filter(|a| *a == NO_MOD_PROFILE_FLAG).count(),
            1
        );

        // Same-path clean launch from home strips `--mod-profile` & receipt and emits `--no-mod-profile` once.
        let clean_same = build_unpatched_home_argv(
            &launched,
            Path::new("/source.z64"),
            StartedBy::Player,
            true,
        );
        assert!(!clean_same.iter().any(|a| a == "--mod-profile"));
        assert!(!clean_same.iter().any(|a| a == APPROVED_MOD_RECEIPT_FLAG));
        assert_eq!(
            clean_same.iter().filter(|a| *a == NO_MOD_PROFILE_FLAG).count(),
            1
        );
    }

    #[test]
    fn relaunch_strips_room_invite_flags_and_bare_deep_link_urls() {
        use clap::Parser as _;
        let cases: &[&[&str]] = &[
            &[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p",
                "--room-invite",
                "fn64://room/ABC234?key=secret",
            ],
            &[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p",
                "--room-invite=fn64://room/ABC234?key=secret",
            ],
            &[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p",
                "fn64://room/ABC234?key=secret",
            ],
            &[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p",
                "FN64://ROOM/ABC234?key=secret",
            ],
            &["/app/fn64", "--profile-dir", "/tmp/p", "fn64://join/ABC234#key=join"],
            &["/app/fn64", "--profile-dir", "/tmp/p", "https://fn64.app/join/ABC234#key=join"],
        ];
        for raw in cases {
            let argv = build_relaunch_argv(&os(raw), Some(Path::new("/game.z64")));
            assert!(
                !argv.iter().any(|a| {
                    a.to_str()
                        .is_some_and(|s| s.contains("ABC234") || s.contains("--room-invite"))
                }),
                "room invite leaked into relaunch argv for {raw:?}: {argv:?}"
            );
            let parsed = crate::cli::Cli::parse_from(&argv);
            assert_eq!(parsed.rom.as_deref(), Some(Path::new("/game.z64")));
            assert_eq!(parsed.room_invite, None);
            assert_eq!(parsed.profile_dir.as_deref(), Some(Path::new("/tmp/p")));
        }
    }

    #[test]
    fn return_to_home_argv_strips_game_flags_preserves_profile_and_carries_notice() {
        use clap::Parser as _;
        let notice = "Demo stopped unexpectedly and returned to Home. Your library and saves are intact. (raw_mmio_read)";
        let raw = os(&[
            "/app/fn64",
            "--profile-dir",
            "/tmp/profile",
            "--rom",
            "/games/demo.z64",
            "--expected-rom-sha256",
            "0123456789abcdef",
            "--players-game",
            "--no-build-first",
            "--home-action",
            "quick-launch",
            "--player-id",
            "player-1",
            "--patch",
            "/patches/mod.bps",
        ]);
        let argv = build_return_to_home_argv(&raw, Some(notice));
        let parsed = crate::cli::Cli::parse_from(&argv);
        assert_eq!(parsed.rom, None);
        assert_eq!(parsed.expected_rom_sha256, None);
        assert!(!parsed.players_game);
        assert_eq!(parsed.home_action, None);
        assert_eq!(parsed.player_id.as_deref(), Some("player-1"));
        assert_eq!(parsed.patch, None);
        assert_eq!(parsed.profile_dir.as_deref(), Some(Path::new("/tmp/profile")));
        assert_eq!(parsed.home_notice.as_deref(), Some(notice));

        // Launching a new game from Home strips the previous --home-notice.
        let next_game = build_relaunch_argv(&argv, Some(Path::new("/games/other.z64")));
        let parsed_next = crate::cli::Cli::parse_from(&next_game);
        assert_eq!(parsed_next.rom.as_deref(), Some(Path::new("/games/other.z64")));
        assert_eq!(parsed_next.home_notice, None);
    }

    #[test]
    fn return_to_home_argv_clears_configured_rom_and_preserves_hyphen_leading_notice() {
        use clap::Parser as _;
        let notice = "-DEMO- stopped unexpectedly and returned to Home. Your library and saves are intact. (raw_mmio_read)";
        let raw = os(&[
            "/app/fn64",
            "--profile-dir",
            "/tmp/profile",
            "--rom",
            "/games/demo.z64",
            "--players-game",
        ]);
        let argv = build_return_to_home_argv(&raw, Some(notice));
        assert!(
            argv.iter()
                .any(|arg| arg == &OsString::from(format!("{HOME_NOTICE_FLAG}={notice}"))),
            "expected single --home-notice=<text> argv element: {argv:?}"
        );
        let parsed = crate::cli::Cli::parse_from(&argv);
        assert_eq!(parsed.home_notice.as_deref(), Some(notice));

        let file: crate::cli::FileConfig = toml::from_str(
            r#"
rom = "/games/configured.z64"
quick-launch = true
mod-profile = "/mods/profile.toml"
"#,
        )
        .expect("parse FileConfig");
        let knobs = crate::cli::Knobs::resolve(parsed, Some(file), |key| match key {
            "FN64_ROM" => Some("/games/env_fn64.z64".to_owned()),
            "ROM" => Some("/games/env_rom.z64".to_owned()),
            _ => None,
        });
        assert!(knobs.check_launch_mode().is_ok());
        assert!(knobs.rom.is_none(), "Home return must not inherit configured/env ROM");
        assert_eq!(knobs.home_notice.as_deref(), Some(notice));
    }

    #[test]
    fn compatibility_fallback_strips_explicit_build_first_across_unpatched_patched_and_mod_argv() {
        use clap::Parser as _;
        let receipt = "b".repeat(64);
        let with_build_first = os(&[
            "/app/fn64",
            "--profile-dir",
            "/tmp/profile",
            "--build-first",
            "--rom",
            "/old.z64",
        ]);

        // Unpatched fallback (`build_first = false`) must strip `--build-first` so clap accepts it.
        let unpatched = build_unpatched_home_argv(
            &with_build_first,
            Path::new("/games/a.z64"),
            StartedBy::Player,
            false,
        );
        assert!(!unpatched.iter().any(|a| a == BUILD_FIRST_FLAG), "{unpatched:?}");
        assert!(unpatched.iter().any(|a| a == NO_BUILD_FIRST_FLAG), "{unpatched:?}");
        let parsed_unpatched = crate::cli::Cli::try_parse_from(&unpatched)
            .unwrap_or_else(|e| panic!("unpatched fallback argv rejected by clap: {e} ({unpatched:?})"));
        assert!(parsed_unpatched.no_build_first);
        assert!(!parsed_unpatched.build_first);

        // Soft-patched fallback (`build_first = false`) must also strip `--build-first`.
        let patched = build_patched_home_argv(
            &with_build_first,
            Path::new("/games/a.z64"),
            Path::new("/patches/mod.bps"),
            StartedBy::Player,
            false,
        );
        assert!(!patched.iter().any(|a| a == BUILD_FIRST_FLAG), "{patched:?}");
        assert!(patched.iter().any(|a| a == NO_BUILD_FIRST_FLAG), "{patched:?}");
        let parsed_patched = crate::cli::Cli::try_parse_from(&patched)
            .unwrap_or_else(|e| panic!("patched fallback argv rejected by clap: {e} ({patched:?})"));
        assert!(parsed_patched.no_build_first);
        assert!(!parsed_patched.build_first);

        // Mod-profile fallback (`build_first = false`) strips `--build-first`, and `build_first = true`
        // strips `--no-build-first` and `--no-launcher`.
        let mod_fallback = build_mod_profile_home_argv(
            &with_build_first,
            Path::new("/games/a.z64"),
            Path::new("/mods/profile.toml"),
            &receipt,
            StartedBy::Player,
            false,
        );
        assert!(!mod_fallback.iter().any(|a| a == BUILD_FIRST_FLAG));
        assert!(mod_fallback.iter().any(|a| a == NO_BUILD_FIRST_FLAG));
        let parsed_mod = crate::cli::Cli::try_parse_from(&mod_fallback)
            .unwrap_or_else(|e| panic!("mod fallback argv rejected by clap: {e} ({mod_fallback:?})"));
        assert!(parsed_mod.no_build_first);

        let with_no_launcher = os(&["/app/fn64", "--no-launcher", "--rom", "/old.z64"]);
        let unpatched_wait = build_unpatched_home_argv(
            &with_no_launcher,
            Path::new("/games/a.z64"),
            StartedBy::Player,
            true,
        );
        assert!(!unpatched_wait.iter().any(|a| a == NO_LAUNCHER_FLAG || a == NO_BUILD_FIRST_FLAG));
        let parsed_wait = crate::cli::Cli::try_parse_from(&unpatched_wait).unwrap();
        assert!(!parsed_wait.no_build_first);
    }

    fn minimal_pe_bytes(with_marker: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; 128];
        bytes[0] = b'M';
        bytes[1] = b'Z';
        bytes[60..64].copy_from_slice(&64u32.to_le_bytes());
        bytes[64..68].copy_from_slice(b"PE\0\0");
        if with_marker {
            bytes.extend_from_slice(&HOME_SHELL_BINARY_MARKER);
        }
        bytes
    }

    fn minimal_native_exe_bytes(with_marker: bool) -> Vec<u8> {
        #[cfg(windows)]
        {
            minimal_pe_bytes(with_marker)
        }
        #[cfg(target_os = "macos")]
        {
            let mut bytes = vec![0xCF, 0xFA, 0xED, 0xFE, 0, 0, 0, 0];
            if with_marker {
                bytes.extend_from_slice(&HOME_SHELL_BINARY_MARKER);
            }
            bytes
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let mut bytes = b"\x7fELF\x02\x01\x01\x00".to_vec();
            if with_marker {
                bytes.extend_from_slice(&HOME_SHELL_BINARY_MARKER);
            }
            bytes
        }
    }

    fn write_test_file(path: &Path, bytes: &[u8], executable: bool) -> PathBuf {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(path, bytes).expect("write test file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .expect("chmod test file");
        }
        #[cfg(not(unix))]
        let _ = executable;
        path.to_path_buf()
    }

    fn make_fake_native_exe(dir: &Path, name: &str, with_marker: bool) -> PathBuf {
        write_test_file(&dir.join(name), &minimal_native_exe_bytes(with_marker), true)
    }

    fn make_fake_macos_app_bundle(root: &Path, with_marker: bool) -> PathBuf {
        let contents = root.join("fn64.app").join("Contents");
        write_test_file(
            &contents.join("Info.plist"),
            b"<plist><dict><key>CFBundleExecutable</key><string>fn64</string></dict></plist>",
            false,
        );
        write_test_file(
            &contents.join("MacOS").join("fn64"),
            &minimal_native_exe_bytes(with_marker),
            true,
        )
    }

    fn test_shell_exe_name() -> &'static str {
        #[cfg(windows)]
        {
            "fn64.exe"
        }
        #[cfg(not(windows))]
        {
            "fn64"
        }
    }

    #[test]
    fn clean_return_to_home_strips_game_settings_and_home_exe_and_preserves_player_id() {
        use clap::Parser as _;
        let receipt = "b".repeat(64);
        let raw = os(&[
            "/profile/aot-cache/deadbeef/fn64-deadbeef",
            "--profile-dir",
            "/tmp/profile",
            "--settings",
            "--rom",
            "/games/demo.z64",
            "--patch",
            "/patches/mod.bps",
            "--memory-rules",
            "/rules/cheats.gs",
            "--mod-profile",
            "/mods/profile.toml",
            "--approved-mod-receipt",
            &receipt,
            "--players-game",
            "--no-build-first",
            "--player-id",
            "player-2",
            "--home-exe",
            "/Applications/fn64.app/Contents/MacOS/fn64",
        ]);
        let argv = build_return_to_home_argv(&raw, None);
        assert!(
            !argv
                .iter()
                .any(|a| a.to_str().is_some_and(|s| s.starts_with(HOME_EXE_FLAG))),
            "internal --home-exe must not leak into Home relaunch argv: {argv:?}"
        );
        assert!(
            !argv
                .iter()
                .any(|a| a.to_str().is_some_and(|s| s.starts_with(HOME_NOTICE_FLAG))),
            "clean Quit to Library must not attach a crash notice: {argv:?}"
        );
        assert!(!argv.iter().any(|a| a == "--settings"));
        assert_eq!(
            argv.iter()
                .filter(|arg| *arg == RETURN_TO_HOME_FLAG)
                .count(),
            1
        );

        let parsed = crate::cli::Cli::parse_from(&argv);
        assert_eq!(parsed.rom, None);
        assert!(!parsed.settings, "returning to Home must not open standalone settings");
        assert_eq!(parsed.patch, None);
        assert_eq!(parsed.memory_rules, None);
        assert_eq!(parsed.mod_profile, None);
        assert_eq!(parsed.approved_mod_receipt, None);
        assert!(!parsed.players_game);
        assert!(!parsed.no_build_first);
        assert_eq!(parsed.home_exe, None);
        assert_eq!(parsed.home_notice, None);
        assert!(parsed.return_to_home);
        assert_eq!(parsed.profile_dir.as_deref(), Some(Path::new("/tmp/profile")));
        assert_eq!(parsed.player_id.as_deref(), Some("player-2"));

        let file: crate::cli::FileConfig = toml::from_str(
            r#"
rom = "/games/configured.z64"
quick-launch = true
"#,
        )
        .expect("parse FileConfig");
        let knobs = crate::cli::Knobs::resolve(parsed, Some(file), |key| match key {
            "FN64_ROM" => Some("/games/env_fn64.z64".to_owned()),
            "ROM" => Some("/games/env_rom.z64".to_owned()),
            _ => None,
        });
        assert!(knobs.check_launch_mode().is_ok());
        assert!(knobs.return_to_home);
        assert!(!knobs.settings);
        assert_eq!(knobs.player_id.as_deref(), Some("player-2"));
        assert!(
            knobs.rom.is_none(),
            "clean Quit to Library must not reboot configured/env ROM"
        );

        // Launching a new game from Home strips --return-to-home.
        let next_game = build_relaunch_argv(&argv, Some(Path::new("/games/other.z64")));
        let parsed_next = crate::cli::Cli::parse_from(&next_game);
        assert!(!parsed_next.return_to_home);
        assert_eq!(
            parsed_next.rom.as_deref(),
            Some(Path::new("/games/other.z64"))
        );
    }

    #[test]
    fn return_to_home_from_play_subcommand_strips_play_and_rom_for_subsequent_launches() {
        use clap::Parser as _;
        let raw = os(&[
            "/app/fn64",
            "play",
            "/games/foo.z64",
            "--profile-dir",
            "/tmp/profile",
            "--settings",
        ]);
        let home_argv = build_return_to_home_argv(&raw, None);
        assert!(
            !home_argv.iter().any(|a| a == "play" || a == "/games/foo.z64"),
            "play subcommand and positional ROM must be stripped: {home_argv:?}"
        );
        let parsed_home = crate::cli::Cli::try_parse_from(&home_argv).expect("Home argv parses");
        assert_eq!(parsed_home.rom, None);
        assert!(!parsed_home.settings);
        assert!(parsed_home.return_to_home);
        assert_eq!(
            parsed_home.profile_dir.as_deref(),
            Some(Path::new("/tmp/profile"))
        );

        // Subsequent game relaunch from Home parses cleanly with no duplicate --rom.
        let next_game = build_relaunch_argv(&home_argv, Some(Path::new("/games/bar.z64")));
        let parsed_next =
            crate::cli::Cli::try_parse_from(&next_game).expect("subsequent game relaunch parses");
        assert_eq!(
            parsed_next.rom.as_deref(),
            Some(Path::new("/games/bar.z64"))
        );
        assert!(!parsed_next.return_to_home);

        // Subsequent online room runner argv built from Home's argv also parses cleanly.
        let mut room_argv = build_relaunch_argv(&home_argv, Some(Path::new("/games/baz.z64")));
        room_argv.extend(os(&[
            "--netplay-role",
            "host",
            "--netplay-bind",
            "127.0.0.1:7000",
            "--netplay-peer",
            "127.0.0.1:7001",
            "--netplay-session",
            "0123456789abcdef0123456789abcdef",
        ]));
        let parsed_room =
            crate::cli::Cli::try_parse_from(&room_argv).expect("room runner relaunch parses");
        assert_eq!(
            parsed_room.rom.as_deref(),
            Some(Path::new("/games/baz.z64"))
        );
    }

    #[test]
    fn native_exec_attaches_and_preserves_parent_home_exe_and_return_to_home_resolves_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile_dir = dir.path().join("profile");
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(&profile_dir));
        let shell_exe = make_fake_native_exe(&dir.path().join("install"), test_shell_exe_name(), true);
        record_home_shell(&paths, &shell_exe).expect("record trusted parent shell");
        let expected_shell = validate_home_exe(&shell_exe, None, Some(&profile_dir))
            .expect("valid recorded shell exe");

        let cache_dir = paths.aot_cache_dir();
        let game_a = make_fake_native_exe(&cache_dir.join("a".repeat(64)), &format!("fn64-{}", "a".repeat(64)), true);
        let game_b = make_fake_native_exe(&cache_dir.join("b".repeat(64)), &format!("fn64-{}", "b".repeat(64)), true);

        // 1. Installed fn64 shell -> Start::Become(game_a) injects --home-exe <shell>.
        let initial_args = os(&[
            shell_exe.to_str().unwrap(),
            "--profile-dir",
            profile_dir.to_str().unwrap(),
            "--rom",
            "/games/a.z64",
            "--players-game",
        ]);
        let native_argv = build_exec_argv(
            &initial_args,
            Some(&shell_exe),
            &game_a,
            false,
            None,
        );
        assert_eq!(native_argv[0], game_a.as_os_str());
        assert_eq!(
            existing_option_arg(&native_argv, HOME_EXE_FLAG),
            Some(expected_shell.as_os_str().to_os_string())
        );

        // 2. Same-binary shell relaunch does NOT emit redundant --home-exe.
        let same_shell_argv = build_exec_argv(
            &initial_args,
            Some(&shell_exe),
            &shell_exe,
            false,
            None,
        );
        assert_eq!(existing_option_arg(&same_shell_argv, HOME_EXE_FLAG), None);

        // 3. Mod-profile native handoff also injects --home-exe <shell>.
        let receipt = "c".repeat(64);
        let mod_native_argv = build_exec_with_approved_mod_receipt_argv(
            &initial_args,
            Some(&shell_exe),
            &game_a,
            false,
            &receipt,
        );
        assert_eq!(
            existing_option_arg(&mod_native_argv, HOME_EXE_FLAG),
            Some(expected_shell.as_os_str().to_os_string())
        );
        assert_eq!(
            existing_option_arg(&mod_native_argv, APPROVED_MOD_RECEIPT_FLAG),
            Some(OsString::from(&receipt))
        );

        // 4. Multi-hop native game_a -> game_b preserves the original shell --home-exe.
        let switched_argv = build_exec_argv(
            &native_argv,
            Some(&game_a),
            &game_b,
            true,
            Some(Path::new("/games/b.z64")),
        );
        assert_eq!(
            existing_option_arg(&switched_argv, HOME_EXE_FLAG),
            Some(expected_shell.as_os_str().to_os_string())
        );

        // 5. Resolving return-to-home from native game_b (both unlinked AOT and
        //    linked native builds) resolves back to the parent fn64 shell exe.
        for linked in [false, true] {
            let resolved = resolve_home_exe_from_args(&switched_argv, Some(&game_b), linked)
                .expect("resolve parent shell exe");
            assert_eq!(resolved, expected_shell);
        }

        // 6. `--home-exe=<path>` spelling also resolves cleanly.
        let eq_args = vec![
            game_b.as_os_str().to_os_string(),
            OsString::from("--profile-dir"),
            profile_dir.as_os_str().to_os_string(),
            OsString::from(format!("{HOME_EXE_FLAG}={}", shell_exe.display())),
        ];
        assert_eq!(
            resolve_home_exe_from_args(&eq_args, Some(&game_b), true).unwrap(),
            expected_shell
        );
    }

    #[test]
    fn return_to_home_trust_accepts_genuine_bundles_and_pe_and_rejects_scripts_and_untrusted_binaries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile_dir = dir.path().join("profile");
        let game_exe = make_fake_native_exe(
            &dir.path().join("aot-cache").join("d".repeat(64)),
            &format!("fn64-{}", "d".repeat(64)),
            true,
        );

        // The compiled test binary itself embeds HOME_SHELL_BINARY_MARKER.
        assert!(
            has_fn64_shell_marker(&std::env::current_exe().expect("current_exe"))
                .expect("scan current_exe")
        );

        // Windows PE header + verbatim `\\?\` prefix stripping checks run on all hosts.
        let pe_ok = write_test_file(&dir.path().join("pe-ok.exe"), &minimal_pe_bytes(true), false);
        assert!(has_pe_magic(&mut std::fs::File::open(&pe_ok).unwrap()).unwrap());
        let pe_script = write_test_file(&dir.path().join("pe-script.exe"), b"#!/bin/sh\nexit 0\n", false);
        assert!(!has_pe_magic(&mut std::fs::File::open(&pe_script).unwrap()).unwrap());
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\C:\Users\jer\fn64\fn64.exe")),
            PathBuf::from(r"C:\Users\jer\fn64\fn64.exe")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\fn64.exe")),
            PathBuf::from(r"\\?\UNC\server\share\fn64.exe")
        );

        // Unrecorded forged fn64.app/Contents/MacOS/fn64 bundle (even with
        // Info.plist + valid native magic + marker) MUST be rejected!
        let forged_bundle = make_fake_macos_app_bundle(&dir.path().join("ForgedApps"), true);
        assert!(
            validate_home_exe(&forged_bundle, Some(&game_exe), Some(&profile_dir)).is_err(),
            "unrecorded forged fn64.app bundle must be rejected without a home-shell.json match"
        );

        // Once legitimately recorded in home-shell.json, the bundle passes —
        // and mutating its bytes afterward (SHA-256 mismatch) MUST reject it!
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(&profile_dir));
        #[cfg(not(windows))]
        {
            record_home_shell(&paths, &forged_bundle).expect("record bundle");
            let validated = validate_home_exe(&forged_bundle, Some(&game_exe), Some(&profile_dir))
                .expect("recorded bundle must pass");
            assert_eq!(
                validated,
                normalize_canonical_path(std::fs::canonicalize(&forged_bundle).unwrap())
            );
            let mut tampered = minimal_native_exe_bytes(true);
            tampered.extend_from_slice(b"tampered");
            write_test_file(&forged_bundle, &tampered, true);
            assert!(
                validate_home_exe(&forged_bundle, Some(&game_exe), Some(&profile_dir)).is_err(),
                "modified binary with stale home-shell.json SHA-256 must be rejected"
            );
        }
        #[cfg(windows)]
        {
            let recorded_win = make_fake_native_exe(
                &dir.path().join("RecordedWin"),
                test_shell_exe_name(),
                true,
            );
            record_home_shell(&paths, &recorded_win).expect("record win shell");
            validate_home_exe(&recorded_win, Some(&game_exe), Some(&profile_dir))
                .expect("recorded win shell must pass");
            let mut tampered = minimal_native_exe_bytes(true);
            tampered.extend_from_slice(b"tampered");
            write_test_file(&recorded_win, &tampered, true);
            assert!(
                validate_home_exe(&recorded_win, Some(&game_exe), Some(&profile_dir)).is_err(),
                "modified binary with stale home-shell.json SHA-256 must be rejected"
            );
        }

        // Sibling directory with aot-engine also MUST be rejected when unrecorded.
        let unrecorded_sibling_dir = dir.path().join("UnrecordedSibling");
        std::fs::create_dir_all(unrecorded_sibling_dir.join("aot-engine")).expect("mkdir aot-engine");
        let unrecorded_sibling =
            make_fake_native_exe(&unrecorded_sibling_dir, test_shell_exe_name(), true);
        assert!(
            validate_home_exe(&unrecorded_sibling, Some(&game_exe), Some(&profile_dir)).is_err(),
            "unrecorded sibling binary must be rejected without a home-shell.json match"
        );

        // Arbitrary `#!/bin/sh` script named `fn64` (even with the marker in a
        // comment AND inside a fake fn64.app bundle) MUST be rejected!
        let script_bundle = dir.path().join("ScriptApp");
        let script_contents = script_bundle.join("fn64.app").join("Contents");
        write_test_file(
            &script_contents.join("Info.plist"),
            b"<plist><dict><key>CFBundleExecutable</key><string>fn64</string></dict></plist>",
            false,
        );
        let mut script_bytes = b"#!/bin/sh\n# ".to_vec();
        script_bytes.extend_from_slice(&HOME_SHELL_BINARY_MARKER);
        script_bytes.extend_from_slice(b"\nexit 0\n");
        let script_fn64 = write_test_file(
            &script_contents.join("MacOS").join(test_shell_exe_name()),
            &script_bytes,
            true,
        );
        assert!(
            validate_home_exe(&script_fn64, Some(&game_exe), Some(&profile_dir)).is_err(),
            "arbitrary #!/bin/sh script named fn64 must be rejected"
        );

        // Native binary WITHOUT fn64's compiled-in shell marker (e.g. a copied
        // system binary like /bin/sh renamed to fn64 inside a fake bundle or
        // sibling install dir) MUST be rejected!
        let unmarked_bundle = make_fake_macos_app_bundle(&dir.path().join("UnmarkedApp"), false);
        assert!(
            validate_home_exe(&unmarked_bundle, Some(&game_exe), Some(&profile_dir)).is_err(),
            "unmarked native binary renamed to fn64 must be rejected"
        );
        let unmarked_sibling_dir = dir.path().join("UnmarkedInstall");
        std::fs::create_dir_all(unmarked_sibling_dir.join("aot-engine")).expect("mkdir aot-engine");
        let unmarked_sibling = make_fake_native_exe(&unmarked_sibling_dir, test_shell_exe_name(), false);
        assert!(
            validate_home_exe(&unmarked_sibling, Some(&game_exe), Some(&profile_dir)).is_err(),
            "unmarked native binary beside aot-engine must be rejected"
        );

        // Even a marked native binary in an untrusted standalone directory
        // (not recorded in home-shell.json, not in fn64.app, no sibling install)
        // MUST be rejected!
        let untrusted_marked = make_fake_native_exe(
            &dir.path().join("untrusted"),
            test_shell_exe_name(),
            true,
        );
        assert!(
            validate_home_exe(&untrusted_marked, Some(&game_exe), Some(&profile_dir)).is_err(),
            "unanchored binary outside any trusted installation must be rejected"
        );

        // Nonexistent path, directory, relative path, traversal, arbitrary name,
        // and per-game AOT binary all fail closed.
        let missing = dir.path().join("missing").join(test_shell_exe_name());
        assert!(validate_home_exe(&missing, Some(&game_exe), Some(&profile_dir)).is_err());

        let dir_named_fn64 = dir.path().join("as_dir").join(test_shell_exe_name());
        std::fs::create_dir_all(&dir_named_fn64).expect("mkdir");
        assert!(validate_home_exe(&dir_named_fn64, Some(&game_exe), Some(&profile_dir)).is_err());

        assert!(validate_home_exe(
            Path::new(test_shell_exe_name()),
            Some(&game_exe),
            Some(&profile_dir)
        )
        .is_err());
        let traversal = dir.path().join("sub").join("..").join(test_shell_exe_name());
        assert!(validate_home_exe(&traversal, Some(&game_exe), Some(&profile_dir)).is_err());

        let arbitrary = make_fake_native_exe(&dir.path().join("other"), "sh", true);
        assert!(validate_home_exe(&arbitrary, Some(&game_exe), Some(&profile_dir)).is_err());
        assert!(validate_home_exe(&game_exe, Some(&game_exe), Some(&profile_dir)).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let non_exec = write_test_file(
                &dir.path().join("nonexec").join("fn64"),
                &minimal_native_exe_bytes(true),
                false,
            );
            assert!(validate_home_exe(&non_exec, Some(&game_exe), Some(&profile_dir)).is_err());

            // World-writable binary named `fn64` fails closed.
            let ww = make_fake_native_exe(&dir.path().join("ww"), "fn64", true);
            std::fs::set_permissions(&ww, std::fs::Permissions::from_mode(0o777))
                .expect("chmod 777");
            assert!(validate_home_exe(&ww, Some(&game_exe), Some(&profile_dir)).is_err());

            // Symlink named `fn64` pointing to an arbitrary non-fn64 binary fails closed.
            let symlink_dir = dir.path().join("sym");
            std::fs::create_dir(&symlink_dir).expect("mkdir");
            let evil_link = symlink_dir.join("fn64");
            std::os::unix::fs::symlink(&arbitrary, &evil_link).expect("symlink");
            assert!(validate_home_exe(&evil_link, Some(&game_exe), Some(&profile_dir)).is_err());
        }

        // Invalid --home-exe in argv must fail closed even for unlinked builds
        // (never silently fall back to current_exe).
        let bad_args = vec![
            game_exe.as_os_str().to_os_string(),
            OsString::from("--profile-dir"),
            profile_dir.as_os_str().to_os_string(),
            OsString::from(HOME_EXE_FLAG),
            script_fn64.as_os_str().to_os_string(),
        ];
        assert!(resolve_home_exe_from_args(&bad_args, Some(&game_exe), false).is_err());
        assert!(resolve_home_exe_from_args(&bad_args, Some(&game_exe), true).is_err());

        // Linked single-title build without --home-exe fails closed rather than
        // re-execing the single-title binary itself.
        let no_home_args = vec![game_exe.as_os_str().to_os_string()];
        assert!(resolve_home_exe_from_args(&no_home_args, Some(&game_exe), true).is_err());
        // Unlinked runtime-ROM binary without --home-exe still resolves current_exe.
        assert_eq!(
            resolve_home_exe_from_args(&no_home_args, Some(&game_exe), false).unwrap(),
            game_exe
        );
    }

    #[test]
    fn home_shell_trust_store_retains_concurrent_installations_and_enforces_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile_dir = dir.path().join("profile");
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(&profile_dir));
        let game_exe = make_fake_native_exe(
            &dir.path().join("aot-cache").join("e".repeat(64)),
            &format!("fn64-{}", "e".repeat(64)),
            true,
        );

        let install_a = make_fake_native_exe(&dir.path().join("install-a"), test_shell_exe_name(), true);
        let mut bytes_b = minimal_native_exe_bytes(true);
        bytes_b.extend_from_slice(b"preview-build-b");
        let install_b = write_test_file(
            &dir.path().join("install-b").join(test_shell_exe_name()),
            &bytes_b,
            true,
        );

        // Recording A then B preserves BOTH entries in home-shell.json.
        record_home_shell(&paths, &install_a).expect("record install A");
        record_home_shell(&paths, &install_b).expect("record install B");

        let expected_a = normalize_canonical_path(std::fs::canonicalize(&install_a).unwrap());
        let expected_b = normalize_canonical_path(std::fs::canonicalize(&install_b).unwrap());
        assert_eq!(
            validate_home_exe(&install_a, Some(&game_exe), Some(&profile_dir))
                .expect("install A must remain valid after B is recorded"),
            expected_a
        );
        assert_eq!(
            validate_home_exe(&install_b, Some(&game_exe), Some(&profile_dir))
                .expect("install B must be valid"),
            expected_b
        );

        // Re-recording A deduplicates by canonical path without evicting B.
        record_home_shell(&paths, &install_a).expect("re-record install A");
        assert_eq!(read_recorded_home_shells(&profile_dir).len(), 2);
        assert!(validate_home_exe(&install_b, Some(&game_exe), Some(&profile_dir)).is_ok());

        // Recording beyond MAX_RECORDED_HOME_SHELLS caps the store cleanly.
        for idx in 0..=MAX_RECORDED_HOME_SHELLS {
            let extra = make_fake_native_exe(
                &dir.path().join(format!("extra-{idx}")),
                test_shell_exe_name(),
                true,
            );
            record_home_shell(&paths, &extra).expect("record extra install");
        }
        assert_eq!(
            read_recorded_home_shells(&profile_dir).len(),
            MAX_RECORDED_HOME_SHELLS
        );
    }

    #[test]
    fn home_shell_record_concurrent_writers_preserve_all_entries() {
        use std::sync::{Arc, Barrier};

        const WRITERS: usize = 8;
        const ITERATIONS: usize = 4;

        let dir = tempfile::tempdir().expect("tempdir");
        let game_exe = make_fake_native_exe(
            &dir.path().join("aot-cache").join("f".repeat(64)),
            &format!("fn64-{}", "f".repeat(64)),
            true,
        );

        let installs: Vec<PathBuf> = (0..WRITERS)
            .map(|idx| {
                let mut bytes = minimal_native_exe_bytes(true);
                bytes.extend_from_slice(format!("concurrent-install-{idx:02}").as_bytes());
                write_test_file(
                    &dir.path()
                        .join(format!("concurrent-install-{idx}"))
                        .join(test_shell_exe_name()),
                    &bytes,
                    true,
                )
            })
            .collect();

        for iter in 0..ITERATIONS {
            let profile_dir = dir.path().join(format!("profile-iter-{iter}"));
            let barrier = Arc::new(Barrier::new(WRITERS));
            let handles: Vec<_> = installs
                .iter()
                .cloned()
                .map(|exe| {
                    let barrier = Arc::clone(&barrier);
                    let profile_dir = profile_dir.clone();
                    std::thread::spawn(move || {
                        let paths = crate::profile_paths::ProfilePaths::resolve(Some(&profile_dir));
                        barrier.wait();
                        record_home_shell(&paths, &exe)
                    })
                })
                .collect();

            for handle in handles {
                handle
                    .join()
                    .expect("writer thread did not panic")
                    .expect("record_home_shell must succeed under concurrent contention");
            }

            let recorded = read_recorded_home_shells(&profile_dir);
            assert_eq!(
                recorded.len(),
                WRITERS,
                "iteration {iter}: all {WRITERS} concurrent installations must survive without lost updates"
            );
            for exe in &installs {
                let expected = normalize_canonical_path(std::fs::canonicalize(exe).unwrap());
                assert_eq!(
                    validate_home_exe(exe, Some(&game_exe), Some(&profile_dir)).unwrap_or_else(
                        |err| panic!(
                            "iteration {iter}: installation {} lost from home-shell.json: {err}",
                            exe.display()
                        )
                    ),
                    expected
                );
            }
        }

        // Verify an independent OS exclusive lock on home-shell.lock blocks
        // record_home_shell until released (interprocess advisory lock check).
        let lock_profile = dir.path().join("profile-external-lock");
        std::fs::create_dir_all(&lock_profile).unwrap();
        let ext_lock_path = lock_profile.join(HOME_SHELL_LOCK_FILE);
        let ext_lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&ext_lock_path)
            .unwrap();
        ext_lock.lock().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let locked_profile = lock_profile.clone();
        let locked_exe = installs[0].clone();
        let blocked_writer = std::thread::spawn(move || {
            let paths = crate::profile_paths::ProfilePaths::resolve(Some(&locked_profile));
            let res = record_home_shell(&paths, &locked_exe);
            let _ = done_tx.send(res);
        });
        assert!(
            matches!(
                done_rx.recv_timeout(std::time::Duration::from_millis(50)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "record_home_shell must block while another handle holds home-shell.lock"
        );
        drop(ext_lock);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("writer completes after external lock drops")
            .expect("record_home_shell succeeds after lock release");
        blocked_writer.join().unwrap();
        assert_eq!(read_recorded_home_shells(&lock_profile).len(), 1);

        // Verify fail-closed lock error leaves an existing home-shell.json intact.
        let fail_profile = dir.path().join("profile-fail-closed");
        let fail_paths = crate::profile_paths::ProfilePaths::resolve(Some(&fail_profile));
        record_home_shell(&fail_paths, &installs[0]).expect("seed home-shell.json");
        let before = std::fs::read(fail_profile.join(HOME_SHELL_RECORD_FILE)).unwrap();
        let lock_path = fail_profile.join(HOME_SHELL_LOCK_FILE);
        std::fs::remove_file(&lock_path).unwrap();
        std::fs::create_dir(&lock_path).unwrap();
        let err = record_home_shell(&fail_paths, &installs[1])
            .expect_err("directory at home-shell.lock must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let after = std::fs::read(fail_profile.join(HOME_SHELL_RECORD_FILE)).unwrap();
        assert_eq!(
            before, after,
            "failed lock acquisition must not corrupt existing home-shell.json"
        );
    }

    #[test]
    fn home_shell_validator_rejects_same_size_byte_flip_on_sha256_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile_dir = dir.path().join("profile");
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(&profile_dir));
        let game_exe = make_fake_native_exe(
            &dir.path().join("aot-cache").join("9".repeat(64)),
            &format!("fn64-{}", "9".repeat(64)),
            true,
        );

        let mut bytes = minimal_native_exe_bytes(true);
        bytes.extend_from_slice(b"payload-tail-for-in-place-flip-check");
        let shell_exe = write_test_file(
            &dir.path().join("install").join(test_shell_exe_name()),
            &bytes,
            true,
        );

        record_home_shell(&paths, &shell_exe).expect("record shell binary");
        let canonical = validate_home_exe(&shell_exe, Some(&game_exe), Some(&profile_dir))
            .expect("unmodified recorded shell must pass");
        let original_len = std::fs::metadata(&canonical).unwrap().len();

        // Flip a single byte in-place inside the trailing payload so the native
        // magic, shell marker, permissions, and exact file length all remain intact.
        {
            use std::io::Seek as _;
            let mut file = std::fs::File::options()
                .read(true)
                .write(true)
                .open(&canonical)
                .expect("open shell binary for in-place byte flip");
            let offset = original_len - 1;
            file.seek(io::SeekFrom::Start(offset)).unwrap();
            let mut byte = [0u8; 1];
            file.read_exact(&mut byte).unwrap();
            byte[0] ^= 0x01;
            file.seek(io::SeekFrom::Start(offset)).unwrap();
            file.write_all(&byte).unwrap();
            file.sync_all().unwrap();
        }

        let tampered_meta = std::fs::metadata(&canonical).unwrap();
        assert_eq!(
            tampered_meta.len(),
            original_len,
            "same-size tamper must preserve exact byte length"
        );
        assert!(
            validate_home_exe_binary(&canonical).is_ok(),
            "in-place tail byte flip must keep native magic and marker intact"
        );
        assert_eq!(
            check_recorded_home_shell(&profile_dir, &canonical, &tampered_meta)
                .expect("check_recorded_home_shell must read trust store cleanly"),
            RecordedHomeShellMatch::Sha256Mismatch,
            "same-size tamper must be rejected specifically on SHA-256 mismatch"
        );
        let err = validate_home_exe(&shell_exe, Some(&game_exe), Some(&profile_dir))
            .expect_err("same-size byte-flipped binary must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            err.to_string().contains("SHA-256 mismatch"),
            "expected SHA-256 mismatch error, got: {err}"
        );
        assert!(
            !err.to_string().contains("size mismatch"),
            "same-size tamper must not report size mismatch: {err}"
        );

        // An I/O error while reading the binary for SHA-256 hashing must
        // propagate as an I/O error rather than a false SHA-256 mismatch.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let unreadable = write_test_file(
                &dir.path().join("unreadable").join(test_shell_exe_name()),
                &bytes,
                true,
            );
            record_home_shell(&paths, &unreadable).expect("record unreadable test shell");
            let unreadable_canonical =
                normalize_canonical_path(std::fs::canonicalize(&unreadable).unwrap());
            let unreadable_meta = std::fs::metadata(&unreadable_canonical).unwrap();
            std::fs::set_permissions(
                &unreadable_canonical,
                std::fs::Permissions::from_mode(0o000),
            )
            .expect("chmod 000");
            if std::fs::File::open(&unreadable_canonical).is_err() {
                let io_err = check_recorded_home_shell(
                    &profile_dir,
                    &unreadable_canonical,
                    &unreadable_meta,
                )
                .expect_err("unreadable binary must return I/O error, not Sha256Mismatch");
                assert_eq!(io_err.kind(), io::ErrorKind::PermissionDenied);
            }
            let _ = std::fs::set_permissions(
                &unreadable_canonical,
                std::fs::Permissions::from_mode(0o755),
            );
        }
    }

    #[test]
    fn home_shell_reader_shared_lock_coordinates_with_writer_exclusive_lock() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let game_exe = make_fake_native_exe(
            &dir.path().join("aot-cache").join("a".repeat(64)),
            &format!("fn64-{}", "a".repeat(64)),
            true,
        );

        let make_install = |tag: &str| {
            let mut bytes = minimal_native_exe_bytes(true);
            bytes.extend_from_slice(tag.as_bytes());
            write_test_file(
                &dir.path().join(tag).join(test_shell_exe_name()),
                &bytes,
                true,
            )
        };
        let install_a = make_install("rw-install-a");
        let install_b = make_install("rw-install-b");
        let install_c = make_install("rw-install-c");

        // 1. Read-only validation against a non-existent household dir must
        //    not create the directory or home-shell.lock.
        let missing_dir = dir.path().join("never-created-profile");
        assert!(
            validate_home_exe(&install_a, Some(&game_exe), Some(&missing_dir)).is_err(),
            "missing profile dir must fail closed as unrecorded"
        );
        assert!(
            !missing_dir.exists(),
            "read-only validator check must not create missing household directories"
        );

        // 2. Seed home-shell.json with install_a, then hold a shared reader
        //    lock on home-shell.lock:
        //    - Another concurrent validator read MUST succeed immediately.
        //    - A concurrent writer (`record_home_shell` for install_b) MUST
        //      block until the shared lock is released.
        let profile_dir = dir.path().join("profile-rw");
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(&profile_dir));
        record_home_shell(&paths, &install_a).expect("seed install_a");

        let shared_lock = lock_home_shell_store_shared(&profile_dir)
            .expect("acquire shared lock")
            .expect("lockfile exists");

        // Concurrent reader succeeds immediately while shared lock is held.
        validate_home_exe(&install_a, Some(&game_exe), Some(&profile_dir))
            .expect("concurrent validator read must succeed under shared lock");

        let (writer_started_tx, writer_started_rx) = mpsc::channel();
        let (writer_done_tx, writer_done_rx) = mpsc::channel();
        let writer_profile = profile_dir.clone();
        let writer_exe = install_b.clone();
        let writer = std::thread::spawn(move || {
            let paths = crate::profile_paths::ProfilePaths::resolve(Some(&writer_profile));
            writer_started_tx.send(()).unwrap();
            let res = record_home_shell(&paths, &writer_exe);
            let _ = writer_done_tx.send(res);
        });
        writer_started_rx.recv().unwrap();
        // While shared_lock is held, writer cannot acquire exclusive lock or
        // advance `home-shell.json` to include install_b.
        assert!(
            matches!(
                writer_done_rx.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "writer must block while a reader holds shared home-shell.lock"
        );
        assert_eq!(
            read_recorded_home_shells_unlocked(&profile_dir).len(),
            1,
            "home-shell.json must remain untouched while shared reader lock is held"
        );

        drop(shared_lock);
        writer_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer finishes promptly after shared lock drops")
            .expect("record_home_shell succeeds after shared lock drops");
        writer.join().unwrap();
        assert_eq!(read_recorded_home_shells(&profile_dir).len(), 2);

        // 3. Hold the exclusive writer lock on home-shell.lock while spawning a
        //    validator reader for install_c (not yet in home-shell.json!).
        //    Verify the reader blocks until the writer finishes persisting
        //    install_c and drops the exclusive lock, then observes install_c
        //    and returns Ok!
        let excl_lock =
            lock_home_shell_store_exclusive(&profile_dir).expect("acquire exclusive writer lock");
        let (reader_started_tx, reader_started_rx) = mpsc::channel();
        let (reader_done_tx, reader_done_rx) = mpsc::channel();
        let reader_profile = profile_dir.clone();
        let reader_exe = install_c.clone();
        let reader_game = game_exe.clone();
        let reader = std::thread::spawn(move || {
            reader_started_tx.send(()).unwrap();
            let res = validate_home_exe(&reader_exe, Some(&reader_game), Some(&reader_profile));
            let _ = reader_done_tx.send(res);
        });
        reader_started_rx.recv().unwrap();
        assert!(
            matches!(
                reader_done_rx.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "validator reader must block while writer holds exclusive home-shell.lock"
        );

        let canonical_c = validate_home_exe_binary(&install_c).unwrap();
        let meta_c = std::fs::metadata(&canonical_c).unwrap();
        let sha_c = sha256_file(&canonical_c).unwrap();
        persist_recorded_home_shells_locked(&profile_dir, canonical_c.clone(), meta_c.len(), sha_c)
            .expect("persist install_c under exclusive lock");
        drop(excl_lock);

        let validated = reader_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader completes promptly after exclusive lock drops")
            .expect("reader must observe install_c persisted before exclusive lock dropped");
        reader.join().unwrap();
        assert_eq!(validated, canonical_c);

        // 4. Legacy trust store (home-shell.json exists without home-shell.lock)
        //    still validates cleanly and establishes home-shell.lock.
        std::fs::remove_file(profile_dir.join(HOME_SHELL_LOCK_FILE)).unwrap();
        assert!(!profile_dir.join(HOME_SHELL_LOCK_FILE).exists());
        assert_eq!(
            validate_home_exe(&install_c, Some(&game_exe), Some(&profile_dir))
                .expect("legacy home-shell.json without lockfile must validate"),
            canonical_c
        );
        assert!(profile_dir.join(HOME_SHELL_LOCK_FILE).is_file());
    }
}
