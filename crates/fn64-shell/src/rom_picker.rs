//! The platform's own ROM file dialog. Blocks, so call it off the event loop.

use std::path::PathBuf;

use winit::window::Window;

/// The window a dialog belongs to, in a form another thread can hold.
#[derive(Clone, Copy, Default)]
pub struct Owner {
    #[cfg(windows)]
    hwnd: Option<std::num::NonZeroIsize>,
}

impl Owner {
    #[cfg(windows)]
    pub fn of(window: Option<&Window>) -> Self {
        use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
        let hwnd = window
            .and_then(|window| window.window_handle().ok())
            .and_then(|handle| match handle.as_raw() {
                RawWindowHandle::Win32(handle) => Some(handle.hwnd),
                _ => None,
            });
        Self { hwnd }
    }

    #[cfg(not(windows))]
    pub fn of(_window: Option<&Window>) -> Self {
        Self {}
    }
}

/// Ask for one ROM. `None` is a cancel.
#[cfg(target_os = "macos")]
pub fn pick_rom(_owner: Owner) -> Result<Option<PathBuf>, String> {
    let output = std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "POSIX path of (choose file with prompt \"Choose a Nintendo 64 ROM\")",
        ])
        .output()
        .map_err(|error| format!("cannot open the file dialog: {error}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8(output.stdout)
        .map_err(|_| "the chosen path is not UTF-8: drop the file instead".to_owned())?;
    let path = path.trim_end_matches('\n');
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

/// Ask for one ROM. `None` is a cancel.
///
/// `IFileOpenDialog` rather than `GetOpenFileNameW`: only the former can
/// promise to leave the working directory alone, and a relaunch hands this
/// process's relative arguments to the next one.
#[cfg(windows)]
pub fn pick_rom(owner: Owner) -> Result<Option<PathBuf>, String> {
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::OsStringExt as _;

    use windows::core::{w, HRESULT};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR,
        SIGDN_FILESYSPATH,
    };

    /// Balances a successful `CoInitializeEx`, after the dialog is released.
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: made only after this thread's `CoInitializeEx` succeeded.
            unsafe { CoUninitialize() };
        }
    }

    let failed = |error: windows::core::Error| format!("cannot open the file dialog: {error}");
    // SAFETY: no reserved argument; balanced by `Apartment`.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
        .ok()
        .map_err(failed)?;
    let _apartment = Apartment;

    // The extensions `fn64-rom-intake` accepts, plus the ZIP it unpacks.
    let filters = [
        COMDLG_FILTERSPEC {
            pszName: w!("Nintendo 64 ROMs"),
            pszSpec: w!("*.z64;*.n64;*.v64;*.rom;*.zip"),
        },
        COMDLG_FILTERSPEC {
            pszName: w!("All files"),
            pszSpec: w!("*.*"),
        },
    ];
    // SAFETY: COM is initialised on this thread and the literals are static.
    let dialog = unsafe {
        let create = || -> windows::core::Result<IFileOpenDialog> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetTitle(w!("Choose a Nintendo 64 ROM"))?;
            dialog.SetFileTypes(&filters)?;
            dialog.SetOptions(
                dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_NOCHANGEDIR,
            )?;
            Ok(dialog)
        };
        create().map_err(failed)?
    };
    let owner = owner.hwnd.map(|hwnd| HWND(hwnd.get() as *mut c_void));
    // SAFETY: a handle whose window is gone fails the call.
    if let Err(error) = unsafe { dialog.Show(owner) } {
        if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
            return Ok(None);
        }
        return Err(failed(error));
    }
    // SAFETY: `Show` succeeded, so there is a result, and its name is a
    // NUL-terminated string this call owns until `CoTaskMemFree`.
    let path = unsafe {
        let name = dialog
            .GetResult()
            .and_then(|item| item.GetDisplayName(SIGDN_FILESYSPATH))
            .map_err(failed)?;
        let path = OsString::from_wide(name.as_wide());
        CoTaskMemFree(Some(name.0.cast()));
        path
    };
    Ok(Some(PathBuf::from(path)))
}

/// No dialog here.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn pick_rom(_owner: Owner) -> Result<Option<PathBuf>, String> {
    Err("No file dialog on this platform: drop a ROM on the window.".to_owned())
}
