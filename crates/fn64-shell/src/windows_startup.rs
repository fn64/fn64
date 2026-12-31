//! Process-wide Windows policy, installed before desktop or graphics initialization.

use crate::profile_paths::ProfilePaths;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use windows_sys::Win32::System::LibraryLoader::{
    SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

static LAUNCH_DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn initialize() {
    // SAFETY: SetDefaultDllDirectories takes only flags. The dialog may change
    // cwd while a different thread loads a compiler or a graphics backend.
    let ok = unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
    };
    assert_ne!(
        ok,
        0,
        "cannot restrict Windows DLL search: {}",
        std::io::Error::last_os_error()
    );
    LAUNCH_DIR.get_or_init(|| std::env::current_dir().expect("cannot resolve launch directory"));
}

pub fn launch_dir() -> &'static Path {
    LAUNCH_DIR
        .get()
        .expect("Windows startup must precede relaunch")
}

#[allow(dead_code)]
pub fn install_log(paths: &ProfilePaths) {
    crate::runtime_log::init(paths);
    crate::runtime_log::install_location_only_panic_hook();
}

#[allow(dead_code)]
pub fn rom_rejected() {
    crate::runtime_log::warn("intake", "ROM rejected");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_processes_use_launch_directory() {
        initialize();
        let child = crate::relaunch::child_command(&std::env::current_exe().unwrap(), &[]);
        assert_eq!(child.get_current_dir(), Some(launch_dir()));
    }

    #[test]
    fn system_dx12_compiler_remains_available() {
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        initialize();
        // SAFETY: static terminated strings, valid module handle. As in
        // wgpu-hal's FXC fallback, keep the module loaded for process lifetime.
        unsafe {
            let dll = LoadLibraryW(windows_sys::w!("d3dcompiler_47.dll"));
            assert!(!dll.is_null());
            assert!(GetProcAddress(dll, windows_sys::s!("D3DCompile")).is_some());
        }
    }

    #[test]
    fn log_excludes_panic_payloads_and_paths() {
        initialize();
        let dir = tempfile::tempdir().unwrap();
        install_log(&ProfilePaths::resolve(Some(dir.path())));
        let _ = std::panic::catch_unwind(|| panic!("private marker"));
        rom_rejected();
        let log = std::fs::read_to_string(dir.path().join("fn64.log")).unwrap();
        assert!(log.contains("panic (windows_startup.rs:"));
        assert!(!log.contains(['/', '\\']));
        assert!(log.contains("ROM rejected"));
        assert!(!log.contains("private marker"));
        assert!(!log.contains(dir.path().to_str().unwrap()));
    }
}
