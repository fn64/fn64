//! Terminal output from a windowed Windows executable.
//!
//! A release build uses the `windows` subsystem, so starting it from Explorer
//! opens no console. Windows then connects it to none when it IS started from a
//! terminal either, and `--help`, `--print-config` and the startup banner would
//! vanish. [`attach_to_parent`] joins the parent's console when there is one.
//! The terminal does not wait for a windowed program, so its prompt may come
//! back before the output does.

use std::ffi::c_void;
use std::os::windows::io::IntoRawHandle as _;

const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;
const FILE_TYPE_DISK: u32 = 1;
const FILE_TYPE_PIPE: u32 = 3;

#[link(name = "kernel32")]
extern "system" {
    fn AttachConsole(process_id: u32) -> i32;
    fn GetStdHandle(which: u32) -> *mut c_void;
    fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
    fn GetFileType(handle: *mut c_void) -> u32;
}

/// Send stdout and stderr to the console this process was started from, except
/// where they are already redirected to a file or pipe. Does nothing without
/// such a console, or when the process already has one.
pub fn attach_to_parent() {
    let streams = [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|which| {
        // SAFETY: both take any value and only read process state.
        let handle = unsafe { GetStdHandle(which) };
        let kind = unsafe { GetFileType(handle) };
        let redirected = kind == FILE_TYPE_DISK || kind == FILE_TYPE_PIPE;
        (which, redirected.then_some(handle))
    });
    // SAFETY: takes no pointers; fails without a parent console.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        return;
    }
    for (which, redirected) in streams {
        // Attaching may replace a redirected handle, so put it back.
        let handle = redirected.or_else(|| {
            let console = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("CONOUT$")
                .ok()?;
            // Left open: it is this process's stdout or stderr from now on.
            Some(console.into_raw_handle().cast())
        });
        if let Some(handle) = handle {
            // SAFETY: an open handle that nothing closes.
            unsafe { SetStdHandle(which, handle) };
        }
    }
}
