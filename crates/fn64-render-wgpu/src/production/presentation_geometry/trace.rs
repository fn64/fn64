//! Opt-in per-field event trace for the presentation-geometry pipeline.
//!
//! `FN64_GEOMETRY_TRACE=<path>` arms it for the process. Unarmed, each probe is one
//! `OnceLock` read and a branch. Armed, events append to a preallocated buffer under an
//! uncontended mutex; a writer thread drains it off the render, worker and shell threads,
//! and `flush` drains the rest synchronously at shell exit. Every row carries the VI tick
//! (`ViPresentation::noise_seed`) of the native field it concerns, so worker and shell rows
//! join on the same identity.

use std::io::Write as _;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const NONE: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// Render thread: field accepted into the pending slot. a = replaced pending tick.
    Submit,
    /// Render thread: submission refused. a = 1 slot lock busy, 2 worker closed.
    SubmitRefused,
    /// Render thread: `prepare_field` refused. a = refusal discriminant.
    OfferRefused,
    /// Emulation thread: a target's replay history restarted. a = `replay::Loss`, b = target address.
    HistoryLost,
    /// Worker: job taken from pending. a = 1 when its epoch is already stale.
    JobStart,
    /// Worker: GPU raster finished. a = raster ns, b = 1 when the cached raster was reused.
    Raster,
    /// Worker: job finished. a = service ns, b = 0 published, 1 discarded, 2 refused image.
    JobEnd,
    /// Worker: publishing replaced an untaken ready result. a = dropped tick.
    ReadyReplaced,
    /// Shell: take attempt. a = 0 none due, 1 lock busy, 2 taken, 3 stale/expired/closed.
    Take,
    /// Shell: one playback selection. See [`SelectRow`].
    Select,
}

#[derive(Clone, Copy)]
struct Event {
    t_ns: u64,
    kind: Kind,
    thread: u8,
    tick: u64,
    v: [u64; 7],
}

/// One shell selection. `current_tick` is the field offered this pump.
#[derive(Clone, Copy, Debug)]
pub struct SelectRow {
    pub current_tick: u64,
    pub completed_tick: u64,
    /// 0 enhanced, 1 native, 2 hold, 3 current.
    pub choice: u8,
    /// 0 no completion, 1 used, 2 wrong allocation, 3 older than due,
    /// 4 scale mismatch, 5 refused image, 6 pending image, 7 discontinuity,
    /// 8 on time, held back during the run of good fields required for recovery.
    pub completion: u8,
    pub eligible: u64,
    pub displayed_tick: u64,
    pub pending_front: u64,
    pub pending_back: u64,
}

struct Recorder {
    path: String,
    origin: Instant,
    events: Mutex<Vec<Event>>,
    written: Mutex<std::fs::File>,
}

const CAPACITY: usize = 1 << 15;

fn recorder() -> Option<&'static Recorder> {
    static RECORDER: OnceLock<Option<&'static Recorder>> = OnceLock::new();
    *RECORDER.get_or_init(|| {
        let path = crate::diag_env::diag_env("FN64_GEOMETRY_TRACE")?;
        let mut file = std::fs::File::create(&path)
            .unwrap_or_else(|error| panic!("FN64_GEOMETRY_TRACE={path}: cannot create: {error}"));
        writeln!(file, "t_ns\tthread\tkind\ttick\tv0\tv1\tv2\tv3\tv4\tv5\tv6")
            .expect("geometry trace header");
        let recorder: &'static Recorder = Box::leak(Box::new(Recorder {
            path: path.clone(),
            origin: Instant::now(),
            events: Mutex::new(Vec::with_capacity(CAPACITY)),
            written: Mutex::new(file),
        }));
        eprintln!("[fn64-geometry-trace] armed FN64_GEOMETRY_TRACE={path}");
        std::thread::Builder::new()
            .name("fn64-geometry-trace".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(250));
                recorder.drain();
            })
            .expect("geometry trace writer thread");
        Some(recorder)
    })
}

thread_local! {
    static THREAD: u8 = match std::thread::current().name() {
        Some("fn64-presentation-geometry") => b'w',
        Some("main") => b'm',
        _ => b'r',
    };
}

impl Recorder {
    fn push(&self, kind: Kind, tick: u64, v: [u64; 7]) {
        let t_ns = self.origin.elapsed().as_nanos() as u64;
        let thread = THREAD.with(|t| *t);
        self.events.lock().unwrap().push(Event {
            t_ns,
            kind,
            thread,
            tick,
            v,
        });
    }

    fn drain(&self) {
        let mut file = self.written.lock().unwrap();
        let events = std::mem::replace(
            &mut *self.events.lock().unwrap(),
            Vec::with_capacity(CAPACITY),
        );
        let mut out = std::io::BufWriter::new(&mut *file);
        let field = |v: u64| {
            if v == NONE {
                "-".to_string()
            } else {
                v.to_string()
            }
        };
        for e in events {
            let mut row = format!(
                "{}\t{}\t{:?}\t{}",
                e.t_ns,
                e.thread as char,
                e.kind,
                field(e.tick)
            );
            for v in e.v {
                row.push('\t');
                row.push_str(&field(v));
            }
            writeln!(out, "{row}")
                .unwrap_or_else(|error| panic!("FN64_GEOMETRY_TRACE={}: {error}", self.path));
        }
        out.flush()
            .unwrap_or_else(|error| panic!("FN64_GEOMETRY_TRACE={}: {error}", self.path));
    }
}

#[inline]
pub fn armed() -> bool {
    recorder().is_some()
}

#[inline]
pub fn record(kind: Kind, tick: u64, a: u64, b: u64) {
    if let Some(recorder) = recorder() {
        recorder.push(kind, tick, [a, b, NONE, NONE, NONE, NONE, NONE]);
    }
}

pub fn record_select(row: SelectRow) {
    if let Some(recorder) = recorder() {
        recorder.push(
            Kind::Select,
            row.current_tick,
            [
                row.completed_tick,
                u64::from(row.choice),
                u64::from(row.completion),
                row.eligible,
                row.displayed_tick,
                row.pending_front,
                row.pending_back,
            ],
        );
    }
}

/// Write every buffered row now. Call once the shell has emitted its final counters.
pub fn flush() {
    if let Some(recorder) = recorder() {
        recorder.drain();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unarmed_trace_is_inert() {
        // The test harness never sets FN64_GEOMETRY_TRACE.
        if !crate::diag_env::diag_env_present("FN64_GEOMETRY_TRACE") {
            assert!(!armed());
            record(Kind::Submit, 1, NONE, NONE);
            flush();
        }
    }
}
