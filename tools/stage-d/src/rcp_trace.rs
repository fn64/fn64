//! Private, bounded RCP history for a selected range of pump starts.
use fn64_runtime::{
    device::DeviceTraceKind,
    rcp_trace::{self, Event, History},
};
use std::{
    cell::Cell,
    fs::{File, OpenOptions},
    io::{self, Write},
    ops::Range,
    path::Path,
    sync::OnceLock,
};

#[derive(Clone, Debug)]
pub struct Window {
    fields: Range<u64>,
    watch: Range<u32>,
}

impl Window {
    pub fn parse(spec: &str) -> Option<Self> {
        let mut parts = spec.split(':');
        let fields = parts.next()?.parse().ok()?..parts.next()?.parse().ok()?;
        let hex = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok();
        let watch = match parts.next() {
            None => 0..0,
            Some(start) => {
                let range = hex(start)?..hex(parts.next()?)?;
                if range.is_empty() || range.end > 0x800000 {
                    return None;
                }
                range
            }
        };
        if fields.is_empty() || parts.next().is_some() {
            return None;
        }
        Some(Self { fields, watch })
    }

    pub fn begin(&self, field: u64) {
        if self.fields.contains(&field) {
            FIELD.set(field);
            rcp_trace::start(65_536, self.watch.clone(), fn64_abi::sim_time());
        }
    }
}

thread_local! {
    static FIELD: Cell<u64> = const { Cell::new(0) };
}
static OUTPUT: OnceLock<File> = OnceLock::new();

pub fn open(dir: &Path) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(dir.join("rcp-trace.log"))?;
    OUTPUT.set(file).expect("one trace per run");
    Ok(())
}

pub fn flush() -> io::Result<()> {
    let Some(history) = rcp_trace::finish() else {
        return Ok(());
    };
    let file = OUTPUT
        .get()
        .ok_or_else(|| io::Error::other("missing RCP trace file"))?;
    let mut out = io::BufWriter::new(file);
    write_history(&mut out, FIELD.get(), history)?;
    out.flush()
}

fn write_history(out: &mut impl Write, field: u64, history: History) -> io::Result<()> {
    writeln!(
        out,
        "pump={field} dropped={} retained={}",
        history.dropped,
        history.records.len()
    )?;
    for (i, r) in history.records.iter().enumerate() {
        write!(
            out,
            "{} master={} dispatch_pc={:x?} ",
            history.dropped + i as u64,
            r.master,
            r.dispatch_pc
        )?;
        match r.event {
            Event::Device {
                kind: DeviceTraceKind::SpTaskAdmitted { task_addr, header },
                pending,
                mask,
            } => writeln!(
                out,
                "admit addr={task_addr:?} type={} flags={:#x} pending={pending:#x} mask={mask:#x}",
                header.task_type, header.flags
            )?,
            event => writeln!(out, "{event:x?}")?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_and_write_ranges_are_half_open() {
        let spec = Window::parse("4:6:0x10:20").unwrap();
        assert_eq!(spec.fields, 4..6);
        assert_eq!(spec.watch, 16..32);
        assert!(Window::parse("0:1").unwrap().watch.is_empty());
        for bad in [
            "1",
            "2:2",
            "3:2",
            "0:1:0",
            "0:1:8:8",
            "0:1:0:800001",
            "0:1:0:8:x",
        ] {
            assert!(Window::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn history_marks_overflow_and_retains_order() {
        rcp_trace::start(1, 0..0, 27);
        for pc in [1, 2] {
            rcp_trace::record(Event::Interrupt {
                pc,
                cause: 0,
                status: 0,
            });
        }
        let mut out = Vec::new();
        write_history(&mut out, 9, rcp_trace::finish().unwrap()).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("pump=9 dropped=1 retained=1\n1 master=27 "));
        assert!(text.contains("pc: 2,"));
    }
}
