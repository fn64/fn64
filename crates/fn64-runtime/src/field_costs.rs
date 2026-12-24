//! Lab-only exclusive host spans. The desktop supplies its thread clock.
//! Neither the clock nor any measurement is read by the guest scheduler.

use std::cell::RefCell;
use std::time::{Duration, Instant};

pub type CpuClock = fn() -> Option<Duration>;

#[derive(Clone, Copy, Debug, Default)]
pub struct Cost {
    pub calls: u64,
    pub wall_ns: u64,
    pub cpu_ns: u64,
    pub sampled_wall_ns: u64,
    pub samples: u64,
    pub missing: u64,
}

impl Cost {
    fn add(&mut self, other: Self) {
        self.calls += other.calls;
        self.wall_ns += other.wall_ns;
        self.cpu_ns += other.cpu_ns;
        self.sampled_wall_ns += other.sampled_wall_ns;
        self.samples += other.samples;
        self.missing += other.missing;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Breakdown<const N: usize> {
    pub enclosing: Cost,
    pub parts: [Cost; N],
}

impl<const N: usize> Default for Breakdown<N> {
    fn default() -> Self {
        Self {
            enclosing: Cost::default(),
            parts: [Cost::default(); N],
        }
    }
}

impl<const N: usize> Breakdown<N> {
    pub fn add(&mut self, other: &Self) {
        self.enclosing.add(other.enclosing);
        for (dst, src) in self.parts.iter_mut().zip(other.parts) {
            dst.add(src);
        }
    }
}

#[derive(Clone, Copy)]
pub enum Picture {
    Vi,
    CacheLookup,
    CacheHitCopy,
    CacheFill,
    Filter,
    Dither,
    RepeatDither,
    CoveragePack,
    Upload,
    GpuWait,
    Fallback,
    Stage,
    Prepare,
    Window,
}

pub const PICTURE_NAMES: [&str; 14] = [
    "vi_other",
    "cache_lookup",
    "cache_hit_copy",
    "cache_fill",
    "cpu_filter",
    "dither",
    "repeat_dither",
    "coverage_pack",
    "upload",
    "gpu_wait",
    "fallback",
    "stage",
    "prepare_other",
    "window_other",
];

#[derive(Clone, Copy)]
pub enum Sound {
    Setup,
    Execute,
    Dma,
    Commit,
    Join,
}

pub const SOUND_NAMES: [&str; 5] = ["setup", "execute", "dma", "commit", "join"];
pub const BUCKET_NAMES: [&str; 4] = [
    "paced_audio_suspended",
    "paced_audio_terminal",
    "other_audio_suspended",
    "other_audio_terminal",
];

#[derive(Clone, Debug, Default)]
pub struct Video {
    pub time: Breakdown<{ PICTURE_NAMES.len() }>,
    pub upload_bytes: u64,
    pub host_fallbacks: u64,
}

impl Video {
    pub fn add(&mut self, other: &Self) {
        self.time.add(&other.time);
        self.upload_bytes += other.upload_bytes;
        self.host_fallbacks += other.host_fallbacks;
    }
}

type Segment = Breakdown<{ SOUND_NAMES.len() }>;

#[derive(Debug, Default)]
pub struct Field {
    pub video: Video,
    pub audio: [Segment; BUCKET_NAMES.len()],
    pub steps: [u64; BUCKET_NAMES.len()],
    pub sampled_steps: [u64; BUCKET_NAMES.len()],
}

#[derive(Clone, Copy)]
struct Stamp {
    at: Instant,
    cpu: Option<Duration>,
}

impl Stamp {
    fn read(clock: Option<CpuClock>) -> Self {
        Self {
            at: Instant::now(),
            cpu: clock.and_then(|read| read()),
        }
    }
}

// A phase switch ends one exclusive interval and starts the next at the
// very same timestamp. The outer clock is read independently of the sum.
#[derive(Default)]
struct Track {
    active: Option<(usize, Stamp)>,
    first: Option<Stamp>,
    clock: Option<CpuClock>,
    missing: bool,
}

impl Track {
    fn switch<const N: usize>(
        &mut self,
        next: Option<usize>,
        entering: bool,
        totals: &mut Breakdown<N>,
    ) -> Option<usize> {
        let now = Stamp::read(self.clock);
        let prior = self.active.take();
        if let Some((i, last)) = prior {
            let part = &mut totals.parts[i];
            let ns = (now.at - last.at).as_nanos() as u64;
            part.wall_ns += ns;
            if self.clock.is_some() {
                if let Some(cpu) = now.cpu.zip(last.cpu).and_then(|(b, a)| b.checked_sub(a)) {
                    part.cpu_ns += cpu.as_nanos() as u64;
                    part.sampled_wall_ns += ns;
                } else {
                    self.missing = true;
                    part.missing += 1;
                }
            }
        } else {
            self.first = Some(now);
            self.missing = false;
        }
        if let Some(i) = next {
            self.active = Some((i, now));
            if entering {
                totals.parts[i].calls += 1;
                totals.parts[i].samples += u64::from(self.clock.is_some());
            }
        } else {
            let start = self.first.take().expect("cost span was opened");
            let all = &mut totals.enclosing;
            all.calls += 1;
            let ns = (now.at - start.at).as_nanos() as u64;
            all.wall_ns += ns;
            if self.clock.is_some() {
                all.samples += 1;
                if self.missing {
                    all.missing += 1;
                } else if let (Some(a), Some(b)) = (start.cpu, now.cpu) {
                    all.cpu_ns += (b - a).as_nanos() as u64;
                    all.sampled_wall_ns += ns;
                }
            }
        }
        prior.map(|(i, _)| i)
    }
}

#[derive(Default)]
struct Lab {
    field: Field,
    video: Track,
    sound: Track,
    segment: Segment,
    sequence: u64,
}

thread_local! {
    static LAB: RefCell<Lab> = RefCell::new(Lab::default());
}

pub fn begin(clock: CpuClock) {
    LAB.with_borrow_mut(|lab| {
        lab.video.clock = Some(clock);
    });
}

pub fn finish() -> Field {
    LAB.with_borrow_mut(|lab| {
        assert!(lab.video.active.is_none() && lab.sound.active.is_none());
        lab.video.clock = None;
        std::mem::take(&mut lab.field)
    })
}

#[must_use]
pub struct Span {
    audio: bool,
    previous: Option<usize>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for Span {
    fn drop(&mut self) {
        LAB.with_borrow_mut(|lab| {
            if self.audio {
                let _ = lab.sound.switch(self.previous, false, &mut lab.segment);
            } else {
                let _ = lab
                    .video
                    .switch(self.previous, false, &mut lab.field.video.time);
            }
        });
    }
}

pub fn picture(stage: Picture) -> Option<Span> {
    LAB.with_borrow_mut(|lab| {
        lab.video.clock?;
        let previous = lab
            .video
            .switch(Some(stage as usize), true, &mut lab.field.video.time);
        Some(Span {
            audio: false,
            previous,
            _thread: std::marker::PhantomData,
        })
    })
}

pub fn upload(bytes: usize) -> Option<Span> {
    let span = picture(Picture::Upload)?;
    LAB.with_borrow_mut(|lab| lab.field.video.upload_bytes += bytes as u64);
    Some(span)
}

pub fn host_fallback() {
    LAB.with_borrow_mut(|lab| {
        if lab.video.clock.is_some() {
            lab.field.video.host_fallbacks += 1;
        }
    });
}

pub fn begin_segment() {
    LAB.with_borrow_mut(|lab| {
        if lab.video.clock.is_none() {
            return;
        }
        // Sample before the task header or exit is known. Avoid locking
        // to a regular pattern of suspensions and terminal slices.
        lab.sequence = lab.sequence.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let draw = lab.sequence ^ (lab.sequence >> 27) ^ (lab.sequence >> 45);
        lab.sound.clock = if draw & 15 == 0 {
            lab.video.clock
        } else {
            None
        };
        let _ = lab
            .sound
            .switch(Some(Sound::Setup as usize), true, &mut lab.segment);
    });
}

pub fn sound(stage: Sound) -> Option<Span> {
    LAB.with_borrow_mut(|lab| {
        lab.sound.active?;
        let previous = lab
            .sound
            .switch(Some(stage as usize), true, &mut lab.segment);
        Some(Span {
            audio: true,
            previous,
            _thread: std::marker::PhantomData,
        })
    })
}

pub fn finish_segment(audio: bool, paced: bool, suspended: bool, steps: u64) {
    LAB.with_borrow_mut(|lab| {
        if lab.sound.active.is_none() {
            return;
        }
        let _ = lab.sound.switch(None, false, &mut lab.segment);
        if audio {
            let bucket = usize::from(!paced) * 2 + usize::from(!suspended);
            lab.field.audio[bucket].add(&lab.segment);
            lab.field.steps[bucket] += steps;
            if lab.sound.clock.is_some() {
                lab.field.sampled_steps[bucket] += steps;
            }
        }
        lab.segment = Segment::default();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick() -> Option<Duration> {
        thread_local! {
            static CPU: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        }
        CPU.set(CPU.get() + 7);
        Some(Duration::from_nanos(CPU.get()))
    }

    fn closes<const N: usize>(time: &Breakdown<N>) {
        let sum = |get: fn(&Cost) -> u64| time.parts.iter().map(get).sum::<u64>();
        assert_eq!(sum(|p| p.wall_ns), time.enclosing.wall_ns);
        assert_eq!(sum(|p| p.cpu_ns), time.enclosing.cpu_ns);
        assert_eq!(sum(|p| p.sampled_wall_ns), time.enclosing.sampled_wall_ns);
    }

    #[test]
    fn nested_wait_and_transfer_partition_the_outer_clock() {
        begin(tick);
        {
            let _vi = picture(Picture::Vi);
            drop(picture(Picture::CacheLookup));
            let _fallback = picture(Picture::Fallback);
            drop(picture(Picture::GpuWait));
            drop(upload(40));
        }
        let video = finish().video;
        closes(&video.time);
        assert_eq!(video.upload_bytes, 40);
        assert_eq!(video.time.enclosing.calls, 1);
        assert_eq!(video.time.enclosing.cpu_ns, 63);
        assert_eq!(video.time.parts[Picture::Fallback as usize].cpu_ns, 21);
        assert_eq!(video.time.parts[Picture::GpuWait as usize].cpu_ns, 7);
        assert!(picture(Picture::Filter).is_none());
    }

    #[test]
    fn every_exit_partitions_sampled_cpu_and_all_wall_including_dma_and_joins() {
        begin(tick);
        for i in 0..4 {
            for _ in 0..512 {
                begin_segment();
                {
                    let _execute = sound(Sound::Execute);
                    drop(sound(Sound::Dma));
                }
                {
                    let _commit = sound(Sound::Commit);
                    drop(sound(Sound::Join));
                }
                finish_segment(true, i < 2, i % 2 == 0, 30);
            }
        }
        begin_segment();
        finish_segment(false, false, false, 99);
        for bucket in finish().audio {
            closes(&bucket);
            assert_eq!(bucket.enclosing.calls, 512);
            let samples = bucket.enclosing.samples;
            assert!((1..512).contains(&samples));
            for phase in bucket.parts {
                assert_eq!(phase.calls, 512);
                assert_eq!(phase.samples, samples);
            }
            assert_eq!(bucket.parts[Sound::Dma as usize].cpu_ns, 7 * samples);
            assert_eq!(bucket.parts[Sound::Execute as usize].cpu_ns, 14 * samples);
            assert_eq!(bucket.parts[Sound::Commit as usize].cpu_ns, 14 * samples);
        }
    }
}
