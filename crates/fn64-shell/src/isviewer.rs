//! Line buffering for the session-local ISViewer cartridge port.
use std::io::Write;

// Bound even a guest that never writes a newline.
const MAX_LINE_BYTES: usize = 64 * 1024;

pub fn attach(mut output: impl Write + 'static) {
    let mut line = Vec::new();
    let mut failed = false;
    fn64_abi::attach_debug_port(move |bytes| {
        if failed {
            return;
        }
        for &byte in bytes {
            line.push(byte);
            if byte == b'\n' || line.len() == MAX_LINE_BYTES {
                let text: String = String::from_utf8_lossy(&line)
                    .chars()
                    .filter(|&c| matches!(c, '\n' | '\t') || !c.is_control())
                    .collect();
                line.clear();
                if let Err(error) = output
                    .write_all(text.as_bytes())
                    .and_then(|_| output.flush())
                {
                    eprintln!("ISViewer stdout failed: {error}");
                    failed = true;
                    return;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Knobs};
    use clap::Parser;
    use std::{cell::RefCell, io, rc::Rc};

    #[derive(Default, Clone)]
    struct Output(Rc<RefCell<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn isviewer_streams_sanitized_lines_from_cartridge_writes() {
        let knobs = |args: &[&str]| Knobs::resolve(Cli::parse_from(args), None, |_| None);
        assert!(!knobs(&["fn64"]).debug.isviewer);
        assert!(knobs(&["fn64", "--isviewer"]).debug.isviewer);
        let config = r#"
            [netplay]
            role = "host"
            bind = "127.0.0.1:7000"
            peer = "127.0.0.1:7001"
            session = "0123456789abcdef0123456789abcdef"
        "#;
        let online = Knobs::resolve(
            Cli::parse_from(["fn64", "--isviewer"]),
            Some(toml::from_str(config).unwrap()),
            |_| None,
        );
        assert_eq!(
            online.check_launch_mode(),
            Err(crate::cli::LaunchConflict::NetplayWith("--isviewer"))
        );
        let output = Output::default();
        fn64_abi::load_rom(vec![0; 4096]);
        attach(output.clone());
        let send = |word| {
            fn64_abi::fn64_c_mmio_write_w(0xffff_ffff_b3ff_0020, u32::from_be_bytes(word));
            fn64_abi::fn64_c_mmio_write_w(0xffff_ffff_b3ff_0014, 4);
        };
        send(*b"ab\x1b\xc3");
        assert!(output.0.borrow().is_empty());
        send(*b"\xa9\0\r\n");
        assert_eq!(&*output.0.borrow(), b"ab\xc3\xa9\n");
        send(*b"x\ny\n");
        assert_eq!(&*output.0.borrow(), b"ab\xc3\xa9\nx\ny\n");
        output.0.borrow_mut().clear();
        send([0xc2, 0x9b, 0xff, b'\n']);
        assert_eq!(&*output.0.borrow(), b"\xef\xbf\xbd\n");
        let _ = fn64_abi::teardown_and_reset_session();
    }
}
