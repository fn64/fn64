//! Closed UTF-8 TOML manifest schema (`fn64.mod-profile.v1`), strict path
//! confinement grammar (`RelPath`), typed identifiers, structural bounds, and
//! package dependency graph validation (performed before opening any payload).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use fn64_rom_intake::PatchFormat;
use serde::Deserialize;

use super::extension::{
    parse_extension_decl, ExtensionDecl, RawExtension, MOD_PROFILE_SCHEMA_V2,
};
use crate::memory_rules::MemoryRulesFormat;

pub const MOD_PROFILE_SCHEMA_V1: &str = "fn64.mod-profile.v1";

pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
pub const MAX_TOML_NESTING: usize = 16;
pub const MAX_PACKAGES: usize = 32;
pub const MAX_DEPENDENCY_EDGES: usize = 128;
pub const MAX_PATCHES: usize = 32;
pub const MAX_SETTINGS: usize = 128;
pub const MAX_RULE_FILES: usize = 16;
pub const MAX_TEXTURE_PACKS: usize = 1;
pub const MAX_REL_PATH_BYTES: usize = 240;
pub const MAX_REL_PATH_COMPONENTS: usize = 8;

/// Closed permission capability token for v1 and v2 mod profiles.
///
/// The four extension permissions (`event.vi`, `event.poll`, `snapshot.cells`,
/// `effect.write`) are admitted ONLY in `fn64.mod-profile.v2` manifests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Permission {
    ImagePatch,
    SettingsSimulation,
    SettingsPresentation,
    MemoryRead,
    MemoryWrite,
    TexturesPresent,
    EventVi,
    EventPoll,
    SnapshotCells,
    EffectWrite,
}

impl Permission {
    pub const fn token(self) -> &'static str {
        match self {
            Self::ImagePatch => "image.patch",
            Self::SettingsSimulation => "settings.simulation",
            Self::SettingsPresentation => "settings.presentation",
            Self::MemoryRead => "memory.read",
            Self::MemoryWrite => "memory.write",
            Self::TexturesPresent => "textures.present",
            Self::EventVi => "event.vi",
            Self::EventPoll => "event.poll",
            Self::SnapshotCells => "snapshot.cells",
            Self::EffectWrite => "effect.write",
        }
    }

    pub const fn is_v1_allowed(self) -> bool {
        matches!(
            self,
            Self::ImagePatch
                | Self::SettingsSimulation
                | Self::SettingsPresentation
                | Self::MemoryRead
                | Self::MemoryWrite
                | Self::TexturesPresent
        )
    }

    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "image.patch" => Some(Self::ImagePatch),
            "settings.simulation" => Some(Self::SettingsSimulation),
            "settings.presentation" => Some(Self::SettingsPresentation),
            "memory.read" => Some(Self::MemoryRead),
            "memory.write" => Some(Self::MemoryWrite),
            "textures.present" => Some(Self::TexturesPresent),
            "event.vi" => Some(Self::EventVi),
            "event.poll" => Some(Self::EventPoll),
            "snapshot.cells" => Some(Self::SnapshotCells),
            "effect.write" => Some(Self::EffectWrite),
            _ => None,
        }
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.token())
    }
}

/// Validated profile/package/setting identifier matching `^[a-z][a-z0-9._-]{0,63}$`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProfileId(String);

impl ProfileId {
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let bytes = raw.as_bytes();
        if bytes.is_empty() || bytes.len() > 64 {
            return Err(ManifestError::InvalidId {
                raw: raw.to_owned(),
            });
        }
        if !bytes[0].is_ascii_lowercase() {
            return Err(ManifestError::InvalidId {
                raw: raw.to_owned(),
            });
        }
        if !bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(ManifestError::InvalidId {
                raw: raw.to_owned(),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Exact three-component unsigned decimal version (`u32.u32.u32`, no leading zeros except `0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SemVerTriple {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVerTriple {
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let mut parts = raw.split('.');
        let (Some(a), Some(b), Some(c), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(ManifestError::InvalidVersion {
                raw: raw.to_owned(),
            });
        };
        let parse_comp = |s: &str| -> Result<u32, ManifestError> {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ManifestError::InvalidVersion {
                    raw: raw.to_owned(),
                });
            }
            if s.len() > 1 && s.starts_with('0') {
                return Err(ManifestError::InvalidVersion {
                    raw: raw.to_owned(),
                });
            }
            s.parse::<u32>().map_err(|_| ManifestError::InvalidVersion {
                raw: raw.to_owned(),
            })
        };
        Ok(Self {
            major: parse_comp(a)?,
            minor: parse_comp(b)?,
            patch: parse_comp(c)?,
        })
    }

    pub fn canonical_string(self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl fmt::Display for SemVerTriple {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Decode exactly 64 lowercase ASCII hex characters into `[u8; 32]`.
pub fn parse_sha256_hex(raw: &str) -> Result<[u8; 32], ManifestError> {
    if raw.len() != 64 {
        return Err(ManifestError::InvalidSha256 {
            raw: raw.to_owned(),
        });
    }
    let bytes = raw.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2]).ok_or_else(|| ManifestError::InvalidSha256 {
            raw: raw.to_owned(),
        })?;
        let lo = hex_nibble(bytes[i * 2 + 1]).ok_or_else(|| ManifestError::InvalidSha256 {
            raw: raw.to_owned(),
        })?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Strictly confined manifest-relative path (`Rel`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelPath {
    raw: String,
    components: Vec<String>,
}

impl RelPath {
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let bytes = raw.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_REL_PATH_BYTES {
            return Err(ManifestError::InvalidRelPath {
                raw: raw.to_owned(),
                detail: format!("length must be 1..={MAX_REL_PATH_BYTES} ASCII bytes"),
            });
        }
        if !bytes.iter().all(|b| b.is_ascii()) {
            return Err(ManifestError::InvalidRelPath {
                raw: raw.to_owned(),
                detail: "must be pure ASCII".into(),
            });
        }
        if raw.starts_with('/') || raw.ends_with('/') || raw.contains('\\') {
            return Err(ManifestError::InvalidRelPath {
                raw: raw.to_owned(),
                detail: "must be relative with forward slashes only".into(),
            });
        }
        let parts: Vec<&str> = raw.split('/').collect();
        if parts.is_empty() || parts.len() > MAX_REL_PATH_COMPONENTS {
            return Err(ManifestError::InvalidRelPath {
                raw: raw.to_owned(),
                detail: format!("must have 1..={MAX_REL_PATH_COMPONENTS} path components"),
            });
        }
        let mut components = Vec::with_capacity(parts.len());
        for comp in parts {
            validate_rel_component(raw, comp)?;
            components.push(comp.to_owned());
        }
        Ok(Self {
            raw: raw.to_owned(),
            components,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn components(&self) -> &[String] {
        &self.components
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

fn validate_rel_component(full: &str, comp: &str) -> Result<(), ManifestError> {
    if comp.is_empty() {
        return Err(ManifestError::InvalidRelPath {
            raw: full.to_owned(),
            detail: "empty path component".into(),
        });
    }
    if comp == "." || comp == ".." {
        return Err(ManifestError::InvalidRelPath {
            raw: full.to_owned(),
            detail: "dot path components are forbidden".into(),
        });
    }
    if comp.ends_with(' ') || comp.ends_with('.') {
        return Err(ManifestError::InvalidRelPath {
            raw: full.to_owned(),
            detail: "trailing spaces or dots in path components are forbidden".into(),
        });
    }
    if !comp
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'-'))
    {
        return Err(ManifestError::InvalidRelPath {
            raw: full.to_owned(),
            detail: "path component contains disallowed character".into(),
        });
    }
    let stem = comp.split('.').next().unwrap_or(comp);
    if is_windows_device_name(stem) {
        return Err(ManifestError::InvalidRelPath {
            raw: full.to_owned(),
            detail: format!("reserved device name `{comp}` is forbidden"),
        });
    }
    Ok(())
}

pub(crate) fn is_windows_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Pinned directory handle used to walk relative profile paths component by
/// component without ever reopening a validated pathname.
///
/// On Unix this holds an `O_RDONLY | O_DIRECTORY | O_CLOEXEC` file descriptor
/// and traverses exclusively via `openat(..., O_NOFOLLOW)` and `fdopendir(dup(fd))`.
/// On Windows it rejects reparse points (`FILE_ATTRIBUTE_REPARSE_POINT`) on
/// every component and on opened handles.
pub(crate) struct PinnedDirHandle {
    #[cfg(unix)]
    fd: std::os::unix::io::OwnedFd,
    #[cfg(not(unix))]
    path: PathBuf,
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(unix)]
fn c_string_component(comp: &str, label: &str) -> Result<std::ffi::CString, ManifestError> {
    if comp.is_empty() || comp == "." || comp == ".." || comp.contains('/') || comp.contains('\0') {
        return Err(ManifestError::Confinement {
            path: label.to_owned(),
            detail: format!("invalid path component `{comp}`"),
        });
    }
    std::ffi::CString::new(comp).map_err(|_| ManifestError::Confinement {
        path: label.to_owned(),
        detail: "component contains interior NUL byte".into(),
    })
}

impl PinnedDirHandle {
    /// Open an existing directory as a pinned handle. On Unix, uses
    /// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` so the final component
    /// cannot be a symlink.
    pub(crate) fn open_root(root_dir: &Path, label: &str) -> Result<Self, ManifestError> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt as _;
            use std::os::unix::io::{FromRawFd as _, OwnedFd};

            let c_path = CString::new(root_dir.as_os_str().as_bytes()).map_err(|_| {
                ManifestError::Confinement {
                    path: label.to_owned(),
                    detail: "root directory path contains interior NUL".into(),
                }
            })?;
            let fd = unsafe {
                libc::open(
                    c_path.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                let detail = if err.raw_os_error() == Some(libc::ELOOP) {
                    "root directory is a symlink (forbidden)".into()
                } else {
                    format!("cannot open root directory: {err}")
                };
                return Err(ManifestError::Confinement {
                    path: label.to_owned(),
                    detail,
                });
            }
            // SAFETY: `fd` is a freshly opened owned file descriptor >= 0.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            Ok(Self { fd: owned })
        }
        #[cfg(not(unix))]
        {
            let _ = root_dir;
            Err(ManifestError::Confinement {
                path: label.to_owned(),
                detail: "pinned handle-relative path confinement is unavailable on this platform"
                    .into(),
            })
        }
    }

    /// Set owner-only directory permissions (`0700`) directly on this opened
    /// directory file descriptor (`fchmod`), never by pathname.
    #[cfg(unix)]
    pub(crate) fn fchmod_owner_only(&self, label: &str) -> Result<(), ManifestError> {
        use std::os::unix::io::AsRawFd as _;
        let rc = unsafe { libc::fchmod(self.fd.as_raw_fd(), 0o700) };
        if rc != 0 {
            return Err(ManifestError::Io {
                path: PathBuf::from(label),
                source: io::Error::last_os_error(),
            });
        }
        Ok(())
    }

    /// Return `fstat`-backed metadata for this pinned directory handle.
    pub(crate) fn metadata(&self, label: &str) -> Result<fs::Metadata, ManifestError> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let dup_fd = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return Err(ManifestError::Io {
                    path: PathBuf::from(label),
                    source: io::Error::last_os_error(),
                });
            }
            // SAFETY: `dup_fd` is a newly duplicated owned fd.
            let file = File::from(unsafe { OwnedFd::from_raw_fd(dup_fd) });
            file.metadata().map_err(|source| ManifestError::Io {
                path: PathBuf::from(label),
                source,
            })
        }
        #[cfg(not(unix))]
        {
            fs::symlink_metadata(&self.path).map_err(|source| ManifestError::Io {
                path: PathBuf::from(label),
                source,
            })
        }
    }

    /// Scan this pinned directory directly via its handle to confirm `comp`
    /// exists with exact case and has no case-fold alias in this directory.
    fn check_exact_no_case_alias(&self, comp: &str, label: &str) -> Result<(), ManifestError> {
        let target_lower = comp.to_ascii_lowercase();
        let mut exact_found = false;
        let mut lower_matches = 0usize;
        self.visit_entry_names(label, |name| {
            if name.to_ascii_lowercase() == target_lower {
                lower_matches += 1;
                if name == comp {
                    exact_found = true;
                }
            }
            Ok(true)
        })?;
        if lower_matches > 1 {
            return Err(ManifestError::Confinement {
                path: label.to_owned(),
                detail: format!("case-fold alias collision for component `{comp}`"),
            });
        }
        if !exact_found {
            return Err(ManifestError::Confinement {
                path: label.to_owned(),
                detail: format!("missing or case-mismatched entry `{comp}`"),
            });
        }
        Ok(())
    }

    /// Enumerate entry names directly from this pinned directory handle,
    /// stopping immediately when `visit` returns `Ok(false)` or `Err(_)`.
    fn visit_entry_names(
        &self,
        label: &str,
        mut visit: impl FnMut(&str) -> Result<bool, ManifestError>,
    ) -> Result<(), ManifestError> {
        #[cfg(unix)]
        {
            use std::ffi::CStr;
            use std::os::unix::io::AsRawFd as _;

            let dup_fd = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return Err(ManifestError::Confinement {
                    path: label.to_owned(),
                    detail: format!("cannot dup directory handle: {}", io::Error::last_os_error()),
                });
            }
            // SAFETY: `dup_fd` is owned exclusively by `fdopendir` on success.
            let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
            if dir_ptr.is_null() {
                let err = io::Error::last_os_error();
                unsafe {
                    libc::close(dup_fd);
                }
                return Err(ManifestError::Confinement {
                    path: label.to_owned(),
                    detail: format!("cannot enumerate pinned directory: {err}"),
                });
            }

            struct DirGuard(*mut libc::DIR);
            impl Drop for DirGuard {
                fn drop(&mut self) {
                    unsafe {
                        libc::closedir(self.0);
                    }
                }
            }
            let _guard = DirGuard(dir_ptr);

            // Reset offset to start of directory because `dup` shares the file description offset.
            unsafe {
                libc::rewinddir(dir_ptr);
            }

            loop {
                // SAFETY: POSIX requires clearing errno before readdir to distinguish EOF vs error.
                #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
                unsafe {
                    *libc::__error() = 0;
                }
                #[cfg(target_os = "linux")]
                unsafe {
                    *libc::__errno_location() = 0;
                }

                let entry = unsafe { libc::readdir(dir_ptr) };
                if entry.is_null() {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error().unwrap_or(0) != 0 {
                        return Err(ManifestError::Confinement {
                            path: label.to_owned(),
                            detail: format!("cannot read directory entry: {err}"),
                        });
                    }
                    break;
                }
                // SAFETY: `d_name` is a NUL-terminated C string inside the dirent.
                let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
                let bytes = c_name.to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                let name = std::str::from_utf8(bytes).map_err(|_| ManifestError::Confinement {
                    path: label.to_owned(),
                    detail: "non-UTF-8 filename in confined directory".into(),
                })?;
                if !visit(name)? {
                    break;
                }
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let entries = fs::read_dir(&self.path).map_err(|source| ManifestError::Confinement {
                path: label.to_owned(),
                detail: format!("cannot scan parent directory: {source}"),
            })?;
            for entry in entries {
                let entry = entry.map_err(|source| ManifestError::Confinement {
                    path: label.to_owned(),
                    detail: format!("cannot read directory entry: {source}"),
                })?;
                let os_name = entry.file_name();
                let Some(name) = os_name.to_str() else {
                    return Err(ManifestError::Confinement {
                        path: label.to_owned(),
                        detail: "non-UTF-8 filename in confined directory".into(),
                    });
                };
                if !visit(name)? {
                    break;
                }
            }
            Ok(())
        }
    }

    /// Bounded enumeration of immediate child names directly from this pinned
    /// directory handle. Aborts immediately if more than `max_entries` entries
    /// exist (never collecting an unbounded directory), rejects non-UTF-8 names,
    /// and rejects case-fold filename aliases.
    pub(crate) fn list_entries_bounded(
        &self,
        label: &str,
        max_entries: usize,
    ) -> Result<Vec<String>, ManifestError> {
        let mut names: Vec<String> = Vec::new();
        let mut seen_lower: BTreeSet<String> = BTreeSet::new();
        self.visit_entry_names(label, |name| {
            if names.len() >= max_entries {
                return Err(ManifestError::LimitExceeded {
                    item: label.to_owned(),
                    constraint: format!("directory exceeds maximum {max_entries} entries"),
                });
            }
            if !seen_lower.insert(name.to_ascii_lowercase()) {
                return Err(ManifestError::Confinement {
                    path: label.to_owned(),
                    detail: format!("case-fold filename alias `{name}`"),
                });
            }
            names.push(name.to_owned());
            Ok(true)
        })?;
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        Ok(names)
    }

    /// Open a direct child directory with exact-case + case-fold alias check,
    /// refusing symlinks and non-directories via pinned `openat`.
    pub(crate) fn open_subdir_exact(&self, comp: &str, label: &str) -> Result<Self, ManifestError> {
        self.check_exact_no_case_alias(comp, label)?;
        match self.open_subdir_component(comp, label)? {
            Some(dir) => Ok(dir),
            None => Err(ManifestError::Confinement {
                path: label.to_owned(),
                detail: format!("missing directory `{comp}`"),
            }),
        }
    }

    /// Open a direct child directory via `openat(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
    /// without a case-fold scan. Returns `Ok(None)` iff the entry does not exist.
    pub(crate) fn open_subdir_component(
        &self,
        comp: &str,
        label: &str,
    ) -> Result<Option<Self>, ManifestError> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let c_name = c_string_component(comp, label)?;
            let fd = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(None);
                }
                let detail = match err.raw_os_error() {
                    Some(libc::ELOOP) => format!("symlink `{comp}` is forbidden"),
                    Some(libc::ENOTDIR) => format!("`{comp}` is not a directory"),
                    _ => format!("cannot open directory `{comp}`: {err}"),
                };
                return Err(ManifestError::Confinement {
                    path: label.to_owned(),
                    detail,
                });
            }
            // SAFETY: `fd` is a freshly opened owned file descriptor >= 0.
            Ok(Some(Self {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            }))
        }
        #[cfg(not(unix))]
        {
            let child = self.path.join(comp);
            match fs::symlink_metadata(&child) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(source) => Err(ManifestError::Confinement {
                    path: label.to_owned(),
                    detail: format!("cannot stat `{comp}`: {source}"),
                }),
                Ok(meta) => {
                    #[cfg(windows)]
                    if is_reparse_point(&meta) {
                        return Err(ManifestError::Confinement {
                            path: label.to_owned(),
                            detail: format!("reparse point `{comp}` is forbidden"),
                        });
                    }
                    if meta.file_type().is_symlink() {
                        return Err(ManifestError::Confinement {
                            path: label.to_owned(),
                            detail: format!("symlink `{comp}` is forbidden"),
                        });
                    }
                    if !meta.file_type().is_dir() {
                        return Err(ManifestError::Confinement {
                            path: label.to_owned(),
                            detail: format!("`{comp}` is not a directory"),
                        });
                    }
                    Ok(Some(Self { path: child }))
                }
            }
        }
    }

    /// Open a direct child regular file with exact-case + case-fold alias check,
    /// refusing symlinks and special files via pinned `openat`.
    pub(crate) fn open_regular_file_exact(
        &self,
        comp: &str,
        label: &str,
    ) -> Result<File, ManifestError> {
        self.check_exact_no_case_alias(comp, label)?;
        match self.open_regular_file_component(comp, label)? {
            Some(file) => Ok(file),
            None => Err(ManifestError::Confinement {
                path: label.to_owned(),
                detail: format!("missing regular file `{comp}`"),
            }),
        }
    }

    /// Open a direct child regular file via pinned `openat(O_NOFOLLOW | O_NONBLOCK | O_NOCTTY)`
    /// and verify `fstat` reports a regular file. Returns `Ok(None)` iff not found.
    pub(crate) fn open_regular_file_component(
        &self,
        comp: &str,
        label: &str,
    ) -> Result<Option<File>, ManifestError> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let c_name = c_string_component(comp, label)?;
            let fd = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDONLY
                        | libc::O_NOFOLLOW
                        | libc::O_NONBLOCK
                        | libc::O_NOCTTY
                        | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(None);
                }
                let detail = if err.raw_os_error() == Some(libc::ELOOP) {
                    format!("symlink `{comp}` is forbidden")
                } else {
                    format!("cannot open file `{comp}`: {err}")
                };
                return Err(ManifestError::Confinement {
                    path: label.to_owned(),
                    detail,
                });
            }
            // SAFETY: `fd` is a freshly opened owned file descriptor >= 0.
            let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
            let meta = file.metadata().map_err(|source| ManifestError::Io {
                path: PathBuf::from(label),
                source,
            })?;
            if !meta.file_type().is_file() {
                return Err(ManifestError::Confinement {
                    path: label.to_owned(),
                    detail: format!("`{comp}` is not a regular file"),
                });
            }
            Ok(Some(file))
        }
        #[cfg(not(unix))]
        {
            let child = self.path.join(comp);
            match fs::symlink_metadata(&child) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(source) => Err(ManifestError::Confinement {
                    path: label.to_owned(),
                    detail: format!("cannot stat `{comp}`: {source}"),
                }),
                Ok(sym) => {
                    #[cfg(windows)]
                    if is_reparse_point(&sym) {
                        return Err(ManifestError::Confinement {
                            path: label.to_owned(),
                            detail: format!("reparse point `{comp}` is forbidden"),
                        });
                    }
                    if sym.file_type().is_symlink() || !sym.file_type().is_file() {
                        return Err(ManifestError::Confinement {
                            path: label.to_owned(),
                            detail: format!("`{comp}` is not a regular non-symlink file"),
                        });
                    }
                    let file = File::open(&child).map_err(|source| ManifestError::Io {
                        path: PathBuf::from(label),
                        source,
                    })?;
                    let meta = file.metadata().map_err(|source| ManifestError::Io {
                        path: PathBuf::from(label),
                        source,
                    })?;
                    #[cfg(windows)]
                    if is_reparse_point(&meta) {
                        return Err(ManifestError::Confinement {
                            path: label.to_owned(),
                            detail: format!("opened handle `{comp}` is a reparse point"),
                        });
                    }
                    if !meta.file_type().is_file() {
                        return Err(ManifestError::Confinement {
                            path: label.to_owned(),
                            detail: format!("opened handle `{comp}` is not a regular file"),
                        });
                    }
                    Ok(Some(file))
                }
            }
        }
    }
}

/// Walk `rel` beneath an already-pinned `root` directory handle and return the
/// pinned handle of the target directory without reopening `root` by pathname.
pub(crate) fn open_confined_rel_dir_from(
    root: &PinnedDirHandle,
    rel: &RelPath,
) -> Result<PinnedDirHandle, ManifestError> {
    let mut iter = rel.components.iter();
    let first = iter.next().ok_or_else(|| ManifestError::Confinement {
        path: rel.as_str().to_owned(),
        detail: "empty relative path".into(),
    })?;
    let mut dir = root.open_subdir_exact(first, rel.as_str())?;
    for comp in iter {
        dir = dir.open_subdir_exact(comp, rel.as_str())?;
    }
    Ok(dir)
}

/// Walk `rel` beneath an already-pinned `root` directory handle, open the
/// target regular file through `openat(..., O_NOFOLLOW)`, and read at most
/// `max_bytes` bytes once from that opened handle (never reopening `root` by path).
pub(crate) fn read_confined_rel_file_once_from(
    root: &PinnedDirHandle,
    rel: &RelPath,
    max_bytes: usize,
) -> Result<Vec<u8>, ManifestError> {
    let mut sub: Option<PinnedDirHandle> = None;
    let total = rel.components.len();
    for comp in &rel.components[..total - 1] {
        let cur = sub.as_ref().unwrap_or(root);
        sub = Some(cur.open_subdir_exact(comp, rel.as_str())?);
    }
    let parent = sub.as_ref().unwrap_or(root);
    let file = parent.open_regular_file_exact(&rel.components[total - 1], rel.as_str())?;
    read_file_bounded(file, rel.as_str(), max_bytes)
}

/// Read at most `max_bytes` from an already-opened regular `File` handle,
/// rejecting oversized files before allocating beyond the cap.
pub(crate) fn read_file_bounded(
    file: File,
    label: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ManifestError> {
    let meta = file.metadata().map_err(|source| ManifestError::Io {
        path: PathBuf::from(label),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(ManifestError::Confinement {
            path: label.to_owned(),
            detail: "opened handle is not a regular file".into(),
        });
    }
    if meta.len() > max_bytes as u64 {
        return Err(ManifestError::LimitExceeded {
            item: label.to_owned(),
            constraint: format!("file exceeds {max_bytes}-byte limit"),
        });
    }
    let mut out = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit)
        .read_to_end(&mut out)
        .map_err(|source| ManifestError::Io {
            path: PathBuf::from(label),
            source,
        })?;
    if out.len() > max_bytes {
        return Err(ManifestError::LimitExceeded {
            item: label.to_owned(),
            constraint: format!("file exceeds {max_bytes}-byte limit"),
        });
    }
    Ok(out)
}

/// Strictly typed setting value parsed without implicit coercion.
#[derive(Debug, Clone, PartialEq)]
pub enum ProfileSettingValue {
    Bool(bool),
    Enum(String),
    Int(i64),
    Float(f32),
}

impl ProfileSettingValue {
    pub const fn kind_token(&self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::Enum(_) => "enum",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyDecl {
    pub id: ProfileId,
    pub version: SemVerTriple,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchDecl {
    pub path: RelPath,
    pub sha256: [u8; 32],
    pub format: PatchFormat,
    pub input_sha256: [u8; 32],
    pub output_sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingOverrideDecl {
    pub key: ProfileId,
    pub value: ProfileSettingValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesDecl {
    pub path: RelPath,
    pub sha256: [u8; 32],
    pub format: MemoryRulesFormat,
    pub target_sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TexturePackDecl {
    pub path: RelPath,
    pub tree_sha256: [u8; 32],
    pub target_sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq)]
pub struct PackageDecl {
    pub id: ProfileId,
    pub version: SemVerTriple,
    pub dependencies: Vec<DependencyDecl>,
    pub permissions: BTreeSet<Permission>,
    pub patches: Vec<PatchDecl>,
    pub settings: Vec<SettingOverrideDecl>,
    pub memory_rules: Vec<RulesDecl>,
    pub texture_pack: Option<TexturePackDecl>,
    pub extension: Option<ExtensionDecl>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModProfileManifest {
    pub schema: String,
    pub id: ProfileId,
    pub source_sha256: [u8; 32],
    pub output_sha256: [u8; 32],
    pub packages: Vec<PackageDecl>,
}

/// Deterministic, typed manifest parse and structural validation errors.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("failed to read mod profile `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("mod profile manifest is not valid UTF-8: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
    #[error("mod profile TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error(
        "unsupported mod profile schema `{found}` (expected `{MOD_PROFILE_SCHEMA_V1}` or `{MOD_PROFILE_SCHEMA_V2}`)"
    )]
    UnsupportedSchema { found: String },
    #[error("invalid identifier `{raw}` (must match ^[a-z][a-z0-9._-]{{0,63}}$)")]
    InvalidId { raw: String },
    #[error("invalid version `{raw}` (expected three decimal u32 components without leading zeros)")]
    InvalidVersion { raw: String },
    #[error("invalid SHA-256 digest `{raw}` (expected 64 lowercase hex characters)")]
    InvalidSha256 { raw: String },
    #[error("invalid relative path `{raw}`: {detail}")]
    InvalidRelPath { raw: String, detail: String },
    #[error("path confinement failed for `{path}`: {detail}")]
    Confinement { path: String, detail: String },
    #[error("limit exceeded for `{item}`: {constraint}")]
    LimitExceeded { item: String, constraint: String },
    #[error("package `{package}` item `{item}`: {constraint}")]
    InvalidItem {
        package: String,
        item: String,
        constraint: String,
    },
    #[error("mod profile must contain at least one package")]
    EmptyPackages,
    #[error("mod profile has no patches, settings, memory rules, or texture pack")]
    EmptyProfile,
    #[error("duplicate package id `{id}`")]
    DuplicatePackageId { id: String },
    #[error("package `{package}` declares duplicate dependency `{dep}`")]
    DuplicateDependency { package: String, dep: String },
    #[error("package `{package}` cannot depend on itself")]
    SelfDependency { package: String },
    #[error("package `{package}` depends on missing package `{dep}`")]
    MissingDependency { package: String, dep: String },
    #[error(
        "package `{package}` requires `{dep}` version {expected}, but profile declares {actual}"
    )]
    DependencyVersionMismatch {
        package: String,
        dep: String,
        expected: SemVerTriple,
        actual: SemVerTriple,
    },
    #[error("dependency cycle detected: {chain}")]
    DependencyCycle { chain: String },
    #[error(
        "package `{package}` depends on `{dep}` which is declared later in execution order"
    )]
    DependencyOutOfOrder { package: String, dep: String },
    #[error("profile has no patches so source_sha256 must equal output_sha256")]
    NoPatchOutputMismatch,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    schema: String,
    id: String,
    source_sha256: String,
    output_sha256: String,
    packages: Vec<RawPackage>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPackage {
    id: String,
    version: String,
    dependencies: Vec<RawDep>,
    permissions: Vec<String>,
    patches: Vec<RawPatch>,
    settings: Vec<RawSetting>,
    memory_rules: Vec<RawRules>,
    texture_pack: Option<RawPack>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfileV2 {
    schema: String,
    id: String,
    source_sha256: String,
    output_sha256: String,
    packages: Vec<RawPackageV2>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPackageV2 {
    id: String,
    version: String,
    dependencies: Vec<RawDep>,
    permissions: Vec<String>,
    patches: Vec<RawPatch>,
    settings: Vec<RawSetting>,
    memory_rules: Vec<RawRules>,
    texture_pack: Option<RawPack>,
    extension: Option<RawExtension>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDep {
    id: String,
    version: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPatch {
    path: String,
    sha256: String,
    format: String,
    input_sha256: String,
    output_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSetting {
    key: String,
    kind: String,
    value: toml::Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRules {
    path: String,
    sha256: String,
    format: String,
    target_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPack {
    path: String,
    tree_sha256: String,
    target_sha256: String,
}

fn check_toml_nesting(val: &toml::Value, depth: usize) -> Result<(), ManifestError> {
    if depth > MAX_TOML_NESTING {
        return Err(ManifestError::LimitExceeded {
            item: "manifest".into(),
            constraint: format!("TOML nesting exceeds maximum depth {MAX_TOML_NESTING}"),
        });
    }
    match val {
        toml::Value::Array(items) => {
            for item in items {
                check_toml_nesting(item, depth + 1)?;
            }
        }
        toml::Value::Table(map) => {
            for v in map.values() {
                check_toml_nesting(v, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Open the manifest's parent directory ONCE as a pinned directory handle, read
/// the manifest file itself through that same handle (`openat(..., O_NOFOLLOW)`),
/// parse it, and return `(manifest, pinned_manifest_dir)` so every subsequent
/// patch, rule, and texture-pack read resolves from the exact same pinned handle.
pub(crate) fn load_manifest_with_dir(
    path: &Path,
) -> Result<(ModProfileManifest, PinnedDirHandle), ManifestError> {
    let label = path.display().to_string();
    let dir_path = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| ManifestError::Confinement {
            path: label.clone(),
            detail: "manifest path missing valid UTF-8 filename".into(),
        })?;
    let dir_handle = PinnedDirHandle::open_root(dir_path, &label)?;
    let file = dir_handle
        .open_regular_file_component(file_name, &label)?
        .ok_or_else(|| ManifestError::Io {
            path: path.to_path_buf(),
            source: io::Error::new(io::ErrorKind::NotFound, "mod profile manifest not found"),
        })?;
    let bytes = read_file_bounded(file, &label, MAX_MANIFEST_BYTES)?;
    let manifest = parse_manifest_bytes(&bytes)?;
    Ok((manifest, dir_handle))
}

/// Read and strictly parse a mod-profile manifest from disk (bounded <= 256 KiB,
/// non-blocking regular file opened through its pinned parent directory handle).
pub fn load_manifest_file(path: &Path) -> Result<ModProfileManifest, ManifestError> {
    load_manifest_with_dir(path).map(|(manifest, _)| manifest)
}

/// Strictly parse and validate a `fn64.mod-profile.v1` or `fn64.mod-profile.v2`
/// manifest from UTF-8 bytes.
///
/// Inspects `schema` first so v1 strictly rejects `extension` and v2
/// permissions via closed `RawProfile`, while v2 deserializes via strict
/// `RawProfileV2` requiring exactly one package owning one `extension`.
pub fn parse_manifest_bytes(bytes: &[u8]) -> Result<ModProfileManifest, ManifestError> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::LimitExceeded {
            item: "manifest".into(),
            constraint: format!("manifest exceeds {MAX_MANIFEST_BYTES}-byte limit"),
        });
    }
    let text = std::str::from_utf8(bytes)?;

    // Parse into `toml::Value` first to enforce the nesting depth cap before
    // constructing typed structs.
    let value: toml::Value = toml::from_str(text)?;
    check_toml_nesting(&value, 1)?;

    let schema = value
        .as_table()
        .and_then(|t| t.get("schema"))
        .and_then(toml::Value::as_str)
        .unwrap_or("");

    let (is_v2, raw_schema, raw_id, raw_source, raw_output, raw_packages): (
        bool,
        String,
        String,
        String,
        String,
        Vec<RawPackageV2>,
    ) = if schema == MOD_PROFILE_SCHEMA_V2 {
        let raw: RawProfileV2 = toml::from_str(text)?;
        (
            true,
            raw.schema,
            raw.id,
            raw.source_sha256,
            raw.output_sha256,
            raw.packages,
        )
    } else if schema == MOD_PROFILE_SCHEMA_V1 {
        let raw: RawProfile = toml::from_str(text)?;
        let projected = raw
            .packages
            .into_iter()
            .map(|p| RawPackageV2 {
                id: p.id,
                version: p.version,
                dependencies: p.dependencies,
                permissions: p.permissions,
                patches: p.patches,
                settings: p.settings,
                memory_rules: p.memory_rules,
                texture_pack: p.texture_pack,
                extension: None,
            })
            .collect();
        (
            false,
            raw.schema,
            raw.id,
            raw.source_sha256,
            raw.output_sha256,
            projected,
        )
    } else {
        // Still validate full TOML structure when `schema` is missing/wrong type
        // so malformed manifests report clean parse errors or UnsupportedSchema.
        let _: RawProfile = toml::from_str(text)?;
        return Err(ManifestError::UnsupportedSchema {
            found: schema.to_owned(),
        });
    };

    let id = ProfileId::parse(&raw_id)?;
    let source_sha256 = parse_sha256_hex(&raw_source)?;
    let output_sha256 = parse_sha256_hex(&raw_output)?;

    if raw_packages.is_empty() {
        return Err(ManifestError::EmptyPackages);
    }
    if raw_packages.len() > MAX_PACKAGES {
        return Err(ManifestError::LimitExceeded {
            item: "packages".into(),
            constraint: format!(
                "package count {} exceeds limit {MAX_PACKAGES}",
                raw_packages.len()
            ),
        });
    }

    let mut total_deps = 0usize;
    let mut total_patches = 0usize;
    let mut total_settings = 0usize;
    let mut total_rules = 0usize;
    let mut total_packs = 0usize;
    let mut total_extensions = 0usize;

    let mut packages = Vec::with_capacity(raw_packages.len());
    for raw_pkg in raw_packages {
        let pkg_id = ProfileId::parse(&raw_pkg.id)?;
        let pkg_id_str = pkg_id.as_str().to_owned();
        let version = SemVerTriple::parse(&raw_pkg.version)?;

        total_deps += raw_pkg.dependencies.len();
        if total_deps > MAX_DEPENDENCY_EDGES {
            return Err(ManifestError::LimitExceeded {
                item: pkg_id_str,
                constraint: format!("total dependency edges exceed limit {MAX_DEPENDENCY_EDGES}"),
            });
        }
        let mut dependencies = Vec::with_capacity(raw_pkg.dependencies.len());
        let mut seen_deps = BTreeSet::new();
        for dep in raw_pkg.dependencies {
            let dep_id = ProfileId::parse(&dep.id)?;
            let dep_ver = SemVerTriple::parse(&dep.version)?;
            if dep_id == pkg_id {
                return Err(ManifestError::SelfDependency {
                    package: pkg_id_str,
                });
            }
            if !seen_deps.insert(dep_id.clone()) {
                return Err(ManifestError::DuplicateDependency {
                    package: pkg_id_str,
                    dep: dep_id.as_str().to_owned(),
                });
            }
            dependencies.push(DependencyDecl {
                id: dep_id,
                version: dep_ver,
            });
        }

        let mut permissions = BTreeSet::new();
        for perm_str in raw_pkg.permissions {
            let perm = Permission::from_token(&perm_str)
                .filter(|p| is_v2 || p.is_v1_allowed())
                .ok_or_else(|| ManifestError::InvalidItem {
                    package: pkg_id_str.clone(),
                    item: format!("permissions.{perm_str}"),
                    constraint: "unknown permission token".into(),
                })?;
            if !permissions.insert(perm) {
                return Err(ManifestError::InvalidItem {
                    package: pkg_id_str.clone(),
                    item: format!("permissions.{perm_str}"),
                    constraint: "duplicate permission token".into(),
                });
            }
        }

        total_patches += raw_pkg.patches.len();
        if total_patches > MAX_PATCHES {
            return Err(ManifestError::LimitExceeded {
                item: pkg_id_str,
                constraint: format!("total patches exceed limit {MAX_PATCHES}"),
            });
        }
        let mut patches = Vec::with_capacity(raw_pkg.patches.len());
        for (i, patch) in raw_pkg.patches.into_iter().enumerate() {
            let path = RelPath::parse(&patch.path)?;
            let sha256 = parse_sha256_hex(&patch.sha256)?;
            let format = PatchFormat::from_token(&patch.format).ok_or_else(|| {
                ManifestError::InvalidItem {
                    package: pkg_id_str.clone(),
                    item: format!("patches[{i}].format"),
                    constraint: format!(
                        "unsupported patch format `{}` (expected bps, ips, or vcdiff)",
                        patch.format
                    ),
                }
            })?;
            let input_sha256 = parse_sha256_hex(&patch.input_sha256)?;
            let output_sha256 = parse_sha256_hex(&patch.output_sha256)?;
            patches.push(PatchDecl {
                path,
                sha256,
                format,
                input_sha256,
                output_sha256,
            });
        }

        total_settings += raw_pkg.settings.len();
        if total_settings > MAX_SETTINGS {
            return Err(ManifestError::LimitExceeded {
                item: pkg_id_str,
                constraint: format!("total settings exceed limit {MAX_SETTINGS}"),
            });
        }
        let mut settings = Vec::with_capacity(raw_pkg.settings.len());
        for setting in raw_pkg.settings {
            let key = ProfileId::parse(&setting.key)?;
            let value = parse_strict_setting_value(
                &pkg_id_str,
                key.as_str(),
                &setting.kind,
                &setting.value,
            )?;
            settings.push(SettingOverrideDecl { key, value });
        }

        total_rules += raw_pkg.memory_rules.len();
        if total_rules > MAX_RULE_FILES {
            return Err(ManifestError::LimitExceeded {
                item: pkg_id_str,
                constraint: format!("total memory_rules files exceed limit {MAX_RULE_FILES}"),
            });
        }
        let mut memory_rules = Vec::with_capacity(raw_pkg.memory_rules.len());
        for (i, rule) in raw_pkg.memory_rules.into_iter().enumerate() {
            let path = RelPath::parse(&rule.path)?;
            let sha256 = parse_sha256_hex(&rule.sha256)?;
            let format = MemoryRulesFormat::from_token(&rule.format).ok_or_else(|| {
                ManifestError::InvalidItem {
                    package: pkg_id_str.clone(),
                    item: format!("memory_rules[{i}].format"),
                    constraint: format!(
                        "unsupported rule format `{}` (expected toml or gameshark)",
                        rule.format
                    ),
                }
            })?;
            let target_sha256 = parse_sha256_hex(&rule.target_sha256)?;
            if target_sha256 != output_sha256 {
                return Err(ManifestError::InvalidItem {
                    package: pkg_id_str.clone(),
                    item: format!("memory_rules[{i}].target_sha256"),
                    constraint: "rule file target_sha256 must match profile output_sha256".into(),
                });
            }
            memory_rules.push(RulesDecl {
                path,
                sha256,
                format,
                target_sha256,
            });
        }

        let texture_pack = match raw_pkg.texture_pack {
            None => None,
            Some(pack) => {
                total_packs += 1;
                if total_packs > MAX_TEXTURE_PACKS {
                    return Err(ManifestError::LimitExceeded {
                        item: pkg_id_str,
                        constraint: format!(
                            "at most {MAX_TEXTURE_PACKS} texture_pack is allowed per profile"
                        ),
                    });
                }
                let path = RelPath::parse(&pack.path)?;
                let tree_sha256 = parse_sha256_hex(&pack.tree_sha256)?;
                let target_sha256 = parse_sha256_hex(&pack.target_sha256)?;
                if target_sha256 != output_sha256 {
                    return Err(ManifestError::InvalidItem {
                        package: pkg_id_str.clone(),
                        item: "texture_pack.target_sha256".into(),
                        constraint: "texture_pack target_sha256 must match profile output_sha256"
                            .into(),
                    });
                }
                Some(TexturePackDecl {
                    path,
                    tree_sha256,
                    target_sha256,
                })
            }
        };

        let extension = match raw_pkg.extension {
            None => None,
            Some(raw_ext) => {
                total_extensions += 1;
                if total_extensions > 1 {
                    return Err(ManifestError::LimitExceeded {
                        item: pkg_id_str,
                        constraint: "fn64.mod-profile.v2 allows at most one package owning an extension".into(),
                    });
                }
                Some(parse_extension_decl(&pkg_id, output_sha256, raw_ext)?)
            }
        };

        packages.push(PackageDecl {
            id: pkg_id,
            version,
            dependencies,
            permissions,
            patches,
            settings,
            memory_rules,
            texture_pack,
            extension,
        });
    }

    if is_v2 && total_extensions != 1 {
        return Err(ManifestError::InvalidItem {
            package: id.to_string(),
            item: "extension".into(),
            constraint: "fn64.mod-profile.v2 requires exactly one package owning one extension".into(),
        });
    }

    if total_patches == 0
        && total_settings == 0
        && total_rules == 0
        && total_packs == 0
        && total_extensions == 0
    {
        return Err(ManifestError::EmptyProfile);
    }
    if total_patches == 0 && source_sha256 != output_sha256 {
        return Err(ManifestError::NoPatchOutputMismatch);
    }

    validate_package_graph(&packages)?;

    Ok(ModProfileManifest {
        schema: raw_schema,
        id,
        source_sha256,
        output_sha256,
        packages,
    })
}

fn parse_strict_setting_value(
    package: &str,
    key: &str,
    kind: &str,
    value: &toml::Value,
) -> Result<ProfileSettingValue, ManifestError> {
    match (kind, value) {
        ("bool", toml::Value::Boolean(b)) => Ok(ProfileSettingValue::Bool(*b)),
        ("enum", toml::Value::String(s)) => Ok(ProfileSettingValue::Enum(s.clone())),
        ("int", toml::Value::Integer(i)) => Ok(ProfileSettingValue::Int(*i)),
        ("float", toml::Value::Float(f)) => {
            if !f.is_finite() {
                return Err(ManifestError::InvalidItem {
                    package: package.to_owned(),
                    item: format!("settings.{key}"),
                    constraint: "float setting value must be finite".into(),
                });
            }
            let narrowed = *f as f32;
            if !narrowed.is_finite() || (*f != 0.0 && narrowed == 0.0) {
                return Err(ManifestError::InvalidItem {
                    package: package.to_owned(),
                    item: format!("settings.{key}"),
                    constraint: "float setting value is not representable in f32".into(),
                });
            }
            let canonical = if narrowed == 0.0 { 0.0f32 } else { narrowed };
            Ok(ProfileSettingValue::Float(canonical))
        }
        ("bool" | "enum" | "int" | "float", _) => Err(ManifestError::InvalidItem {
            package: package.to_owned(),
            item: format!("settings.{key}"),
            constraint: format!("setting kind `{kind}` does not match TOML value type (no coercion)"),
        }),
        (other, _) => Err(ManifestError::InvalidItem {
            package: package.to_owned(),
            item: format!("settings.{key}"),
            constraint: format!(
                "unsupported setting kind `{other}` (expected bool, enum, int, or float)"
            ),
        }),
    }
}

fn validate_package_graph(packages: &[PackageDecl]) -> Result<(), ManifestError> {
    let mut index_by_id: BTreeMap<&str, (usize, SemVerTriple)> = BTreeMap::new();
    for (idx, pkg) in packages.iter().enumerate() {
        if index_by_id
            .insert(pkg.id.as_str(), (idx, pkg.version))
            .is_some()
        {
            return Err(ManifestError::DuplicatePackageId {
                id: pkg.id.as_str().to_owned(),
            });
        }
    }

    // 1. Validate existence and exact version match for all declared dependencies.
    for pkg in packages {
        for dep in &pkg.dependencies {
            let Some(&(_, actual_ver)) = index_by_id.get(dep.id.as_str()) else {
                return Err(ManifestError::MissingDependency {
                    package: pkg.id.as_str().to_owned(),
                    dep: dep.id.as_str().to_owned(),
                });
            };
            if actual_ver != dep.version {
                return Err(ManifestError::DependencyVersionMismatch {
                    package: pkg.id.as_str().to_owned(),
                    dep: dep.id.as_str().to_owned(),
                    expected: dep.version,
                    actual: actual_ver,
                });
            }
        }
    }

    // 2. Detect cycles with explicit chain before checking declared order.
    // Color: 0 = unvisited, 1 = visiting (on stack), 2 = done.
    let mut color = vec![0u8; packages.len()];
    let mut stack: Vec<usize> = Vec::new();
    for start in 0..packages.len() {
        if color[start] == 0 {
            dfs_cycle(start, packages, &index_by_id, &mut color, &mut stack)?;
        }
    }

    // 3. Enforce declared execution order: every prerequisite must appear earlier
    // than its consumer (no implicit topological sort).
    for (pkg_idx, pkg) in packages.iter().enumerate() {
        for dep in &pkg.dependencies {
            let (dep_idx, _) = index_by_id[dep.id.as_str()];
            if dep_idx >= pkg_idx {
                return Err(ManifestError::DependencyOutOfOrder {
                    package: pkg.id.as_str().to_owned(),
                    dep: dep.id.as_str().to_owned(),
                });
            }
        }
    }

    Ok(())
}

fn dfs_cycle(
    node: usize,
    packages: &[PackageDecl],
    index_by_id: &BTreeMap<&str, (usize, SemVerTriple)>,
    color: &mut [u8],
    stack: &mut Vec<usize>,
) -> Result<(), ManifestError> {
    color[node] = 1;
    stack.push(node);
    for dep in &packages[node].dependencies {
        let (next, _) = index_by_id[dep.id.as_str()];
        if color[next] == 1 {
            let pos = stack.iter().position(|&idx| idx == next).unwrap_or(0);
            let mut chain: Vec<&str> = stack[pos..]
                .iter()
                .map(|&idx| packages[idx].id.as_str())
                .collect();
            chain.push(packages[next].id.as_str());
            return Err(ManifestError::DependencyCycle {
                chain: chain.join(" -> "),
            });
        }
        if color[next] == 0 {
            dfs_cycle(next, packages, index_by_id, color, stack)?;
        }
    }
    stack.pop();
    color[node] = 2;
    Ok(())
}
