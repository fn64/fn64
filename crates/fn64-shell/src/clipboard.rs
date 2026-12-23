//! Text clipboard access through the platform's own command-line tools.

use std::io::{self, Write};
use std::process::{Command, Stdio};

const COPY: &[&[&str]] = if cfg!(target_os = "macos") {
    &[&["/usr/bin/pbcopy"]]
} else if cfg!(windows) {
    &[&["clip.exe"]]
} else {
    &[&["wl-copy"], &["xclip", "-selection", "clipboard"]]
};

const PASTE: &[&[&str]] = if cfg!(target_os = "macos") {
    &[&["/usr/bin/pbpaste"]]
} else if cfg!(windows) {
    &[&["powershell.exe", "-NoProfile", "-Command", "Get-Clipboard"]]
} else {
    &[
        &["wl-paste", "--no-newline"],
        &["xclip", "-selection", "clipboard", "-o"],
    ]
};

/// Run the first of `tools` that is installed.
fn first_installed<T>(
    tools: &[&[&str]],
    mut run: impl FnMut(&mut Command) -> io::Result<T>,
) -> io::Result<T> {
    let mut missing = io::Error::from(io::ErrorKind::NotFound);
    for tool in tools {
        match run(Command::new(tool[0]).args(&tool[1..])) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing = error,
            done => return done,
        }
    }
    Err(missing)
}

pub fn copy(text: &str) -> io::Result<()> {
    first_installed(COPY, |command| {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(text.as_bytes())?;
        if child.wait()?.success() {
            Ok(())
        } else {
            Err(io::Error::other("the clipboard tool failed"))
        }
    })
}

pub fn paste() -> io::Result<String> {
    let output = first_installed(PASTE, Command::output)?;
    let text = String::from_utf8(output.stdout)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}
