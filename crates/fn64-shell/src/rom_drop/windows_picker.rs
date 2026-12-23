//! Microsoft Learn, GetOpenFileNameW and CommDlgExtendedError. Keep the chosen
//! path as native code units, including any unpaired UTF-16 surrogates.

fn filters() -> Vec<u16> {
    let patterns = fn64_ui::couch::ROM_EXTENSIONS
        .map(|ext| format!("*.{ext}"))
        .join(";");
    format!("Nintendo 64 ROMs\0{patterns}\0All files\0*.*\0\0")
        .encode_utf16()
        .collect()
}

fn selection(buffer: &[u16], accepted: bool, error: u32) -> Result<Option<&[u16]>, String> {
    if !accepted {
        return match error {
            0 => Ok(None),
            code => Err(format!("Windows file dialog failed (0x{code:04x})")),
        };
    }
    match buffer.iter().position(|&c| c == 0) {
        Some(end) if end > 0 => Ok(Some(&buffer[..end])),
        _ => Err("Windows file dialog returned an invalid path".into()),
    }
}

#[cfg(windows)]
pub(super) fn pick_rom() -> Result<Option<std::path::PathBuf>, String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY,
        OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let mut buffer = vec![0u16; 32768];
    let filter = filters();
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrTitle: windows_sys::w!("Choose a Nintendo 64 ROM"),
        lpstrFile: buffer.as_mut_ptr(),
        nMaxFile: buffer.len() as u32,
        Flags: OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_HIDEREADONLY,
        ..Default::default()
    };
    // SAFETY: the strings and writable buffer remain live for
    // the synchronous dialog. Read extended error on this same picker thread.
    let (accepted, error) = unsafe {
        if GetOpenFileNameW(&mut dialog) == 0 {
            (false, CommDlgExtendedError())
        } else {
            (true, 0)
        }
    };
    Ok(selection(&buffer, accepted, error)?.map(|path| OsString::from_wide(path).into()))
}

#[cfg(test)]
mod tests {
    use super::{filters, selection};

    #[test]
    fn filter_pairs_end_in_a_double_nul() {
        let filter = String::from_utf16(&filters()).unwrap();
        let parts: Vec<_> = filter.split('\0').collect();
        assert_eq!(parts.len(), 6);
        assert_eq!(&parts[2..], &["All files", "*.*", "", ""]);
        for ext in fn64_ui::couch::ROM_EXTENSIONS {
            assert!(parts[1].split(';').any(|p| p == format!("*.{ext}")));
        }
    }

    #[test]
    fn preserves_wide_paths_and_ignores_unused_capacity() {
        let mut path: Vec<_> = r"D:\Games\🎮 日本語".encode_utf16().collect();
        path.push(0xd800);
        let mut buffer = path.clone();
        buffer.extend([0, 1, 2]);
        assert_eq!(selection(&buffer, true, 0), Ok(Some(path.as_slice())));
    }

    #[test]
    fn only_cancellation_is_a_success_without_a_path() {
        assert_eq!(selection(&[], false, 0), Ok(None));
        assert!(selection(&[], false, 0x3003).unwrap_err().contains("3003"));
        assert!(selection(&[1, 2], true, 0).is_err());
        assert!(selection(&[0], true, 0).is_err());
    }
}
