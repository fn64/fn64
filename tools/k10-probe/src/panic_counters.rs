//! The `done:` counters as of the last pumped field, published for the panic
//! hook so a run that panics after booting still reports how far it got.

use std::fmt;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
    fence,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Counters {
    pub(crate) vi_fields: u64,
    pub(crate) vi_irqs: u64,
    pub(crate) blank: bool,
    pub(crate) unique_presents: u64,
    pub(crate) gfx_tasks: u64,
    pub(crate) audio_tasks: u64,
    pub(crate) first_gfx_field: Option<u64>,
    pub(crate) first_nonuniform_field: Option<u64>,
}

impl Counters {
    pub(crate) const START: Self = Self {
        vi_fields: 0,
        vi_irqs: 0,
        blank: true,
        unique_presents: 0,
        gfx_tasks: 0,
        audio_tasks: 0,
        first_gfx_field: None,
        first_nonuniform_field: None,
    };
}

/// The `panic_counters:` line, with the `done:` line's `-1` for "no such field".
impl fmt::Display for Counters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let field = |v: Option<u64>| v.map_or(-1, |v| v as i64);
        write!(
            f,
            "[fn64-k10-probe] panic_counters: vi_fields={} vi_irqs={} blank={} unique_presents={} gfx_tasks={} audio_tasks={} first_gfx_field={} first_nonuniform_field={}",
            self.vi_fields,
            self.vi_irqs,
            self.blank,
            self.unique_presents,
            self.gfx_tasks,
            self.audio_tasks,
            field(self.first_gfx_field),
            field(self.first_nonuniform_field),
        )
    }
}

/// A seqlock over [`Counters`]: any thread may panic while the pump thread is
/// mid-publication, and eight independent atomics would then mix two fields'
/// values (e.g. `gfx_tasks > 0` with `first_gfx_field=-1`). Reads never block,
/// because the panicking thread may be the one that would have to wait.
pub(crate) struct Published {
    seq: AtomicU64,
    writer_claimed: AtomicBool,
    vi_fields: AtomicU64,
    vi_irqs: AtomicU64,
    blank: AtomicBool,
    unique_presents: AtomicU64,
    gfx_tasks: AtomicU64,
    audio_tasks: AtomicU64,
    first_gfx_field: AtomicI64,
    first_nonuniform_field: AtomicI64,
}

/// How often a read retries while a write is in flight before giving up. A
/// write is eight stores, so running out means the writer was descheduled.
const READ_ATTEMPTS: u32 = 1 << 16;

impl Published {
    pub(crate) const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            writer_claimed: AtomicBool::new(false),
            vi_fields: AtomicU64::new(0),
            vi_irqs: AtomicU64::new(0),
            blank: AtomicBool::new(true),
            unique_presents: AtomicU64::new(0),
            gfx_tasks: AtomicU64::new(0),
            audio_tasks: AtomicU64::new(0),
            first_gfx_field: AtomicI64::new(-1),
            first_nonuniform_field: AtomicI64::new(-1),
        }
    }

    /// The single writer. Panics if another publisher is live: two writers
    /// would interleave sequence bumps and let a reader accept a torn value.
    pub(crate) fn publisher(&self) -> Publisher<'_> {
        assert!(
            !self.writer_claimed.swap(true, Acquire),
            "panic_counters: a second publisher was claimed while one is live"
        );
        let mut publisher = Publisher { published: self };
        publisher.publish(&Counters::START);
        publisher
    }

    /// The last complete publication, or `None` if a write stayed in flight
    /// for all [`READ_ATTEMPTS`].
    pub(crate) fn read(&self) -> Option<Counters> {
        for _ in 0..READ_ATTEMPTS {
            let before = self.seq.load(Acquire);
            if before & 1 == 0 {
                let field = |v: i64| u64::try_from(v).ok();
                let counters = Counters {
                    vi_fields: self.vi_fields.load(Relaxed),
                    vi_irqs: self.vi_irqs.load(Relaxed),
                    blank: self.blank.load(Relaxed),
                    unique_presents: self.unique_presents.load(Relaxed),
                    gfx_tasks: self.gfx_tasks.load(Relaxed),
                    audio_tasks: self.audio_tasks.load(Relaxed),
                    first_gfx_field: field(self.first_gfx_field.load(Relaxed)),
                    first_nonuniform_field: field(self.first_nonuniform_field.load(Relaxed)),
                };
                fence(Acquire);
                if self.seq.load(Relaxed) == before {
                    return Some(counters);
                }
            }
            std::hint::spin_loop();
        }
        None
    }
}

pub(crate) struct Publisher<'a> {
    published: &'a Published,
}

impl<'a> Publisher<'a> {
    /// `&mut self`: two threads sharing one publisher could interleave
    /// sequence bumps and let a reader accept a torn value.
    pub(crate) fn publish(&mut self, counters: &Counters) {
        let write = self.begin_write();
        let p = self.published;
        let field = |v: Option<u64>| v.map_or(-1, |v| v as i64);
        p.vi_fields.store(counters.vi_fields, Relaxed);
        p.vi_irqs.store(counters.vi_irqs, Relaxed);
        p.blank.store(counters.blank, Relaxed);
        p.unique_presents.store(counters.unique_presents, Relaxed);
        p.gfx_tasks.store(counters.gfx_tasks, Relaxed);
        p.audio_tasks.store(counters.audio_tasks, Relaxed);
        p.first_gfx_field
            .store(field(counters.first_gfx_field), Relaxed);
        p.first_nonuniform_field
            .store(field(counters.first_nonuniform_field), Relaxed);
        drop(write);
    }

    fn begin_write(&mut self) -> WriteInFlight<'a> {
        let seq = &self.published.seq;
        let odd = seq.load(Relaxed).wrapping_add(1);
        seq.store(odd, Relaxed);
        fence(Release);
        WriteInFlight { seq, odd }
    }
}

impl Drop for Publisher<'_> {
    fn drop(&mut self) {
        self.published.writer_claimed.store(false, Release);
    }
}

struct WriteInFlight<'a> {
    seq: &'a AtomicU64,
    odd: u64,
}

impl Drop for WriteInFlight<'_> {
    fn drop(&mut self) {
        self.seq.store(self.odd.wrapping_add(1), Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: Counters = Counters {
        vi_fields: 34,
        vi_irqs: 34,
        blank: true,
        unique_presents: 0,
        gfx_tasks: 0,
        audio_tasks: 4,
        first_gfx_field: None,
        first_nonuniform_field: Some(7),
    };

    #[test]
    fn read_returns_the_last_complete_publication() {
        let published = Published::new();
        let mut publisher = published.publisher();
        assert_eq!(published.read(), Some(Counters::START));
        publisher.publish(&SAMPLE);
        assert_eq!(published.read(), Some(SAMPLE));
    }

    /// The interleaving the seqlock closes: a reader on another thread runs
    /// while the writer has stored some fields of the next field's counters but
    /// not all. It must not return the mix, and must not block.
    #[test]
    fn read_during_a_write_refuses_the_torn_value() {
        let published = Published::new();
        let mut publisher = published.publisher();
        publisher.publish(&SAMPLE);
        let write = publisher.begin_write();
        published.vi_fields.store(35, Relaxed);
        published.gfx_tasks.store(1, Relaxed);
        let read = std::thread::scope(|s| s.spawn(|| published.read()).join().unwrap());
        assert_eq!(read, None);
        drop(write);
        let read = published.read().expect("write completed");
        assert_eq!((read.vi_fields, read.gfx_tasks), (35, 1));
    }

    #[test]
    #[should_panic(expected = "second publisher")]
    fn a_second_live_publisher_is_refused() {
        let published = Published::new();
        let _first = published.publisher();
        let _second = published.publisher();
    }

    #[test]
    fn a_dropped_publisher_can_be_reclaimed() {
        let published = Published::new();
        drop(published.publisher());
        drop(published.publisher());
    }

    #[test]
    fn line_matches_the_done_counter_spelling() {
        assert_eq!(
            SAMPLE.to_string(),
            "[fn64-k10-probe] panic_counters: vi_fields=34 vi_irqs=34 blank=true unique_presents=0 gfx_tasks=0 audio_tasks=4 first_gfx_field=-1 first_nonuniform_field=7"
        );
    }
}
