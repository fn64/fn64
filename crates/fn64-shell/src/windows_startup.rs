//! Process-wide Windows policy, installed before desktop or graphics initialization.

use crate::profile_paths::ProfilePaths;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use windows_sys::Win32::System::LibraryLoader::{
    SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

static LAUNCH_DIR: OnceLock<PathBuf> = OnceLock::new();
static LOG: OnceLock<PathBuf> = OnceLock::new();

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

pub fn install_log(paths: &ProfilePaths) {
    let path = paths.roms_dir().with_file_name("fn64.log");
    if LOG.set(path).is_err() {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Panic payloads, paths and thread names can include user content.
        let (file, line) = info.location().map_or(("unknown", 0), |site| {
            let file = Path::new(site.file()).file_name().and_then(|s| s.to_str());
            (file.unwrap_or("unknown"), site.line())
        });
        append(format_args!("panic ({file}:{line})"));
        previous(info);
    }));
}

pub fn rom_rejected() {
    append(format_args!("ROM rejected"));
}

fn append(event: std::fmt::Arguments<'_>) {
    let Some(path) = LOG.get() else { return };
    let Some(parent) = path.parent() else { return };
    let time = std::time::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs();
    let result = std::fs::create_dir_all(parent)
        .and_then(|_| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        })
        .and_then(|mut file| writeln!(file, "{time} {event}"));
    if result.is_err() {
        let _ = writeln!(std::io::stderr(), "fn64: cannot write profile log");
    }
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
