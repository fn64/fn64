//! Absolute-path fixtures that are absolute on every host.

/// `posix` (an absolute `/`-rooted path) in this host's absolute form:
/// unchanged on Unix, drive `C:` with backslashes on Windows. The path need not exist.
pub(crate) fn absolute(posix: &str) -> String {
    assert!(posix.starts_with('/'), "fixture {posix:?} must be /-rooted");
    if cfg!(windows) {
        format!("C:{}", posix.replace('/', "\\"))
    } else {
        posix.to_owned()
    }
}
