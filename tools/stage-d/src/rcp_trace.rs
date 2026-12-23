//! Private, bounded RCP history for a selected range of pump starts.
use fn64_runtime::{
    device::DeviceTraceKind,
    rcp_trace::{self, Event, History},
    KernelAuthorityEvidenceSnapshot,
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

fn write_header(out: &mut impl Write, kernel: KernelAuthorityEvidenceSnapshot) -> io::Result<()> {
    writeln!(out, "kernel_authority={kernel:?}")?;
    writeln!(out, "Guest kernel queues, drops and thread switches are invisible. Delivery, Swap and Latch are host-only.")?;
    writeln!(out, "RDP and host writes outside executable tracking can be missing. Absence cannot exclude a writer. RSP writes are merged per segment.")?;
    writeln!(out, "Zero-based pump starts, ordinals, counts and master times are decimal. Event fields and dispatch PCs are hex. RSP cycles restart per segment.")
}

pub fn open(dir: &Path, kernel: KernelAuthorityEvidenceSnapshot) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(dir.join("rcp-trace.log"))?;
    write_header(&mut file, kernel)?;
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
        "pump={field} dropped={} retained={} branches_dropped={} branches_retained={}",
        history.dropped,
        history.records.len(),
        history.branches_dropped,
        history.branches.len()
    )?;
    let mut events = history.records.iter().peekable();
    let mut branches = history.branches.iter().peekable();
    loop {
        let r = match (events.peek(), branches.peek()) {
            (None, None) => break,
            (Some(a), Some(b)) if a.ordinal > b.ordinal => branches.next().unwrap(),
            (None, _) => branches.next().unwrap(),
            _ => events.next().unwrap(),
        };
        write!(
            out,
            "{} master={} dispatch_pc={:x?} ",
            r.ordinal, r.master, r.dispatch_pc
        )?;
        match r.event {
            Event::Device {
                kind: DeviceTraceKind::SpTaskAdmitted { task_addr, header },
                pending,
                mask,
            } => writeln!(
                out,
                "admit addr={task_addr:?} type={:x} flags={:#x} pending={pending:#x} mask={mask:#x}",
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
        assert!(text.starts_with(
            "pump=9 dropped=1 retained=1 branches_dropped=0 branches_retained=0\n1 master=27 "
        ));
        assert!(text.contains("pc: 2,"));
    }

    #[test]
    fn header_names_actual_authority_and_blind_spots() {
        use KernelAuthorityEvidenceSnapshot::{GuestKernel, HostKernel};
        for kernel in [GuestKernel, HostKernel] {
            let mut out = Vec::new();
            write_header(&mut out, kernel).unwrap();
            let header = String::from_utf8(out).unwrap();
            assert!(header.starts_with(&format!("kernel_authority={kernel:?}")));
            assert!(header.contains("Guest kernel queues"));
            assert!(header.contains("RDP and host writes"));
        }
    }

    #[test]
    fn branch_flood_keeps_dma_and_global_order() {
        rcp_trace::start(2, 0..0, 42);
        rcp_trace::record(Event::Dma {
            to_rdram: true,
            dram: 32,
            sp: 0,
            descriptor: 7,
            cycle: 1,
        });
        for cycle in 2..102 {
            rcp_trace::record(Event::Branch {
                pc: 8,
                taken: true,
                resume: 8,
                cycle,
            });
        }
        rcp_trace::record(Event::SignalRead {
            status: 0,
            cycle: 102,
        });
        let mut out = Vec::new();
        write_history(&mut out, 4, rcp_trace::finish().unwrap()).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("dropped=0 retained=2 branches_dropped=98 branches_retained=2"));
        let lines: Vec<_> = text.lines().skip(1).collect();
        assert_eq!(lines.len(), 4);
        for (line, (ordinal, kind)) in lines.iter().zip([
            (0, "Dma"),
            (99, "Branch"),
            (100, "Branch"),
            (101, "SignalRead"),
        ]) {
            assert!(line.starts_with(&format!("{ordinal} master=42 ")) && line.contains(kind));
        }
    }
}
