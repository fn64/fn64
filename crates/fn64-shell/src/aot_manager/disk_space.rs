//! Free disk-space probing for native AOT builds.

use std::io;
use std::path::Path;

/// What this user can still write on the disk of `folder`, in bytes.
#[cfg(unix)]
pub(super) fn free_space(folder: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(folder.as_os_str().as_bytes())?;
    // SAFETY: an all-zero statvfs is valid, and statvfs(3) reads a C string and
    // writes only to it.
    let (result, disk) = unsafe {
        let mut disk: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &mut disk), disk)
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)] // The types differ between systems.
    Ok((disk.f_bavail as u64).saturating_mul(disk.f_frsize as u64))
}

/// What this user can still write on the disk of `folder`, in bytes.
#[cfg(windows)]
pub(super) fn free_space(folder: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt as _;
    let wide = encode_windows_wide_path(folder.as_os_str().encode_wide())?;
    let mut available: u64 = 0;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path buffer and `available` is a
    // valid aligned writable `u64`; the optional total-bytes out pointers may be
    // null per `GetDiskFreeSpaceExW` documentation.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn free_space(_folder: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free disk space check is not supported on this platform",
    ))
}

/// Encode a Windows directory path as a NUL-terminated UTF-16 vector suitable
/// for `GetDiskFreeSpaceExW`. Rejects empty paths and interior NULs, and ensures
/// UNC directory names end with a trailing backslash as required by Win32.
#[cfg(any(windows, test))]
fn encode_windows_wide_path(units: impl IntoIterator<Item = u16>) -> io::Result<Vec<u16>> {
    const BACKSLASH: u16 = b'\\' as u16;
    const SLASH: u16 = b'/' as u16;

    let mut wide = Vec::new();
    for unit in units {
        if unit == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory path contains interior NUL",
            ));
        }
        wide.push(unit);
    }
    if wide.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory path is empty",
        ));
    }
    // `GetDiskFreeSpaceExW` requires a trailing backslash on UNC share paths.
    let is_unc = wide.len() >= 2 && wide[0] == BACKSLASH && wide[1] == BACKSLASH;
    if is_unc && !matches!(wide.last().copied(), Some(BACKSLASH | SLASH)) {
        wide.push(BACKSLASH);
    }
    wide.push(0);
    Ok(wide)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_reports_positive_bytes_and_errors_for_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = free_space(dir.path()).unwrap();
        assert!(bytes > 0, "expected positive free space on tempdir");
        let missing = dir.path().join("does-not-exist-subdir");
        assert!(free_space(&missing).is_err());
    }

    #[test]
    fn windows_wide_path_encodes_normal_and_unc_and_rejects_invalid() {
        let normal = encode_windows_wide_path(r"C:\fn64\aot-cache".encode_utf16()).unwrap();
        assert_eq!(normal.last().copied(), Some(0));
        assert_eq!(
            String::from_utf16(&normal[..normal.len() - 1]).unwrap(),
            r"C:\fn64\aot-cache"
        );

        let unc = encode_windows_wide_path(r"\\server\share".encode_utf16()).unwrap();
        assert_eq!(
            String::from_utf16(&unc[..unc.len() - 1]).unwrap(),
            r"\\server\share\"
        );

        let unc_with_slash = encode_windows_wide_path(r"\\server\share\".encode_utf16()).unwrap();
        assert_eq!(
            String::from_utf16(&unc_with_slash[..unc_with_slash.len() - 1]).unwrap(),
            r"\\server\share\"
        );

        assert!(encode_windows_wide_path(std::iter::empty()).is_err());
        assert!(encode_windows_wide_path([b'C' as u16, b':' as u16, 0, b'a' as u16]).is_err());
    }
}
