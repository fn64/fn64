//! Shared field-indexed inputs and post-VI observations for headless diagnostics.

mod stamp;
pub use stamp::{HeadlessPolicy, ReplayClock, TimingStamp, TIMING_REVISION};

use fn64_runtime::ContInput;
use sha2::{Digest, Sha256};
use std::{cell::Cell, io, path::Path, rc::Rc, time::Duration};

/// Port one, indexed by the zero-based VI field, independent of Joybus read count.
pub struct FieldScript {
    pads: Vec<(u16, i8, i8)>,
    sha256: String,
    provenance: &'static str,
}

impl FieldScript {
    pub fn load(path: &Path, expected: &TimingStamp) -> io::Result<Self> {
        Self::decode(&std::fs::read(path)?, expected)
    }

    pub fn provenance(&self) -> &'static str {
        self.provenance
    }

    /// Plain diagnostic rows. Scorers using a separate script table must
    /// verify its stamp before accepting these rows as evidence.
    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        let pads: Vec<(u16, i8, i8)> = serde_json::from_slice(bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Self::from_rows(bytes, pads, "unstamped diagnostic input")
    }

    fn decode(bytes: &[u8], expected: &TimingStamp) -> io::Result<Self> {
        type Pads = Vec<(u16, i8, i8)>;
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Recording {
            timing_stamp: TimingStamp,
            pads: Pads,
        }
        // The nightly perf and parity tools supply bare arrays as stimuli.
        // An object with a missing or bad stamp must never take that path.
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'[') {
            return Self::parse(bytes);
        }
        let recording: Recording = serde_json::from_slice(bytes)?;
        expected.verify(&recording.timing_stamp)?;
        Self::from_rows(bytes, recording.pads, "stamped script")
    }

    fn from_rows(
        bytes: &[u8],
        pads: Vec<(u16, i8, i8)>,
        provenance: &'static str,
    ) -> io::Result<Self> {
        if pads.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty field replay",
            ));
        }
        Ok(Self {
            pads,
            provenance,
            sha256: format!("{:x}", Sha256::digest(bytes)),
        })
    }

    pub fn fields(&self) -> u64 {
        self.pads.len() as u64
    }

    /// SHA-256 of the bytes this script was parsed from.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Row `field`; `None` past the end.
    pub fn input(&self, field: u64) -> Option<ContInput> {
        let &(button, stick_x, stick_y) = self.pads.get(usize::try_from(field).ok()?)?;
        Some(ContInput {
            button,
            stick_x,
            stick_y,
        })
    }

    pub fn install(self) -> Replay {
        let pad = Rc::new(Cell::new(ContInput::default()));
        let held = pad.clone();
        let guard =
            fn64_abi::ControllerReadOverride::install([true, false, false, false], move |port| {
                if port.index() == 0 {
                    held.get()
                } else {
                    ContInput::default()
                }
            });
        Replay {
            script: self,
            pad,
            _guard: guard,
            field_cpu_ns: Vec::new(),
        }
    }
}

pub struct Replay {
    script: FieldScript,
    pad: Rc<Cell<ContInput>>,
    _guard: fn64_abi::ControllerReadOverride,
    field_cpu_ns: Vec<u64>,
}

fn cpu() -> Duration {
    fn64_abi::thread_cpu_time().expect("field replay requires the emulation thread CPU clock")
}

impl Replay {
    /// A dropped sample (e.g. timeout in the pump) records no field.
    fn begin(&mut self) -> FieldSample<'_> {
        let (button, stick_x, stick_y) = self.script.pads[self.field_cpu_ns.len()];
        self.pad.set(ContInput {
            button,
            stick_x,
            stick_y,
        });
        FieldSample {
            replay: self,
            start: cpu(),
        }
    }

    pub fn cpu_ns(&self) -> &[u64] {
        &self.field_cpu_ns
    }

    pub fn input_sha256(&self) -> &str {
        &self.script.sha256
    }
}

struct FieldSample<'a> {
    replay: &'a mut Replay,
    start: Duration,
}

impl FieldSample<'_> {
    fn finish(self, vi_delta: u64) {
        let elapsed = cpu()
            .checked_sub(self.start)
            .expect("thread CPU clock regressed");
        assert_eq!(vi_delta, 1, "field replay requires one VI per pump");
        self.replay.field_cpu_ns.push(
            elapsed
                .as_nanos()
                .try_into()
                .expect("field CPU duration overflow"),
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PumpResult {
    pub delta_vi: u64,
    pub vi_interrupts: u64,
}

/// Pumps without a VI edge that one replayed field absorbs before it fails:
/// boot work before the guest starts VI (field 0 under HostKernel) belongs to
/// the first field.
const MAX_EMPTY_PUMPS_PER_FIELD: u32 = 256;

/// Drain guest work up to the next VI edge. Both diagnostic runners stop
/// *before* dispatching work awakened by that edge, so those reads see the
/// next pad. The interactive shell instead drains work after its retrace.
/// A stopped pump has no sample. Outside replay a pump may end without a VI
/// edge; in replay it keeps pumping the same field, up to
/// [`MAX_EMPTY_PUMPS_PER_FIELD`] pumps.
pub fn pump_to_vi(
    drain: &mut crate::GuestDrain,
    replay: Option<&mut Replay>,
    mut interrupt: impl FnMut(u32) -> bool,
) -> Option<PumpResult> {
    const DEVICE_ADVANCES_PER_PUMP: u32 = 4096;
    let start_vi_interrupts = fn64_abi::device_trace_summary().vi_interrupts;
    let sample = replay.map(Replay::begin);
    let mut inner_steps: u32 = 0;
    let mut empty_pumps: u32 = 0;
    let delta_vi = loop {
        let mut device_advances: u32 = 0;
        loop {
            inner_steps = inner_steps.wrapping_add(1);
            if interrupt(inner_steps) {
                return None;
            }
            let next_priority = fn64_abi::next_runnable_priority();
            let guest_thread_started = fn64_abi::has_started_guest_thread();
            match drain.before_step(next_priority, guest_thread_started) {
                crate::DrainDecision::Step => {
                    assert!(fn64_abi::run_one_step());
                    drain.record_step(
                        next_priority.expect("runnable priority"),
                        guest_thread_started,
                    );
                    if fn64_abi::device_trace_summary().vi_interrupts > start_vi_interrupts {
                        break;
                    }
                }
                crate::DrainDecision::AdvanceField => {
                    if fn64_abi::next_vi_deadline().is_some() {
                        let adv = drain.advance_to_next_device_event();
                        device_advances += 1;
                        if matches!(adv, crate::DeviceAdvance::ViFields { .. }) {
                            break;
                        }
                        if device_advances >= DEVICE_ADVANCES_PER_PUMP {
                            break;
                        }
                    } else if let Some(target) = fn64_abi::next_device_deadline() {
                        let current = fn64_abi::sim_time();
                        fn64_abi::advance_virtual_time(target.max(current));
                        drain.begin_field();
                        device_advances += 1;
                        if device_advances >= DEVICE_ADVANCES_PER_PUMP {
                            break;
                        }
                    } else {
                        drain.begin_field();
                        break;
                    }
                }
            }
        }
        let delta_vi = fn64_abi::device_trace_summary()
            .vi_interrupts
            .saturating_sub(start_vi_interrupts);
        if delta_vi > 0 || sample.is_none() {
            break delta_vi;
        }
        empty_pumps += 1;
        assert!(
            empty_pumps < MAX_EMPTY_PUMPS_PER_FIELD,
            "field replay: no VI edge after {empty_pumps} pumps of up to \
         {DEVICE_ADVANCES_PER_PUMP} device advances (the guest never started VI)"
        );
    };
    if let Some(sample) = sample {
        sample.finish(delta_vi);
    }
    Some(PumpResult {
        delta_vi,
        vi_interrupts: start_vi_interrupts.saturating_add(delta_vi),
    })
}

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

pub struct Deliveries {
    rgba: Vec<u8>,
    pub size: (u32, u32),
    pub last_hash: u64,
    pub blank: bool,
    pub unique: u64,
    pub unsupported: u64,
    pub first_nonuniform: Option<u64>,
}

impl Default for Deliveries {
    fn default() -> Self {
        Self {
            rgba: Vec::new(),
            size: (0, 0),
            last_hash: 0,
            blank: true,
            unique: 0,
            unsupported: 0,
            first_nonuniform: None,
        }
    }
}

impl Deliveries {
    /// A repeated ready field still has a hash. No ready delivery this pump is null.
    pub fn drain(&mut self, field_number: u64) -> Option<u64> {
        let mut delivered = None;
        while let Some(delivery) = fn64_abi::take_presented_post_vi_field() {
            match delivery {
                fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. } => {
                    delivered = Some(self.observe(
                        field_number,
                        (field.width(), field.height()),
                        field.rgba8(),
                    ));
                }
                fn64_abi::PresentedPostViFieldDelivery::Unsupported { .. } => self.unsupported += 1,
            }
        }
        delivered
    }

    fn observe(&mut self, field_number: u64, size: (u32, u32), rgba: &[u8]) -> u64 {
        if size != self.size || rgba != self.rgba.as_slice() {
            self.size = size;
            self.rgba.clear();
            self.rgba.extend_from_slice(rgba);
            self.last_hash = fnv1a_64(rgba);
            let (pixels, _) = rgba.as_chunks::<4>();
            self.blank = pixels.iter().all(|px| *px == pixels[0]);
            self.unique += 1;
            if !self.blank {
                self.first_nonuniform.get_or_insert(field_number);
            }
        }
        self.last_hash
    }
}

pub fn delivery_hash(hash: Option<u64>) -> Option<String> {
    hash.map(|value| format!("{value:016x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_stamp_guards_scripts_and_preserves_diagnostic_arrays() {
        let file = "a".repeat(64);
        let clock = ReplayClock::Rust(fn64_runtime::TimingRevision::PLAY);
        let stamp = TimingStamp::current(&file, [1; 32], clock).unwrap();
        for invalid in ["abc", &"G".repeat(64), &"a".repeat(65)] {
            assert!(TimingStamp::current(invalid, [1; 32], clock).is_err());
        }
        let input = b" [[1,2,3]]";
        let diagnostic = FieldScript::decode(input, &stamp).unwrap();
        assert_eq!(diagnostic.provenance(), "unstamped diagnostic input");
        assert_eq!(diagnostic.sha256, format!("{:x}", Sha256::digest(input)));
        let script = serde_json::json!({"timing_stamp":stamp,"pads":[[1,2,3]]});
        let bytes = script.to_string();
        assert!(FieldScript::parse(bytes.as_bytes()).is_err());
        let checked = FieldScript::decode(bytes.as_bytes(), &stamp).unwrap();
        assert_eq!(checked.provenance(), "stamped script");
        assert_eq!(diagnostic.pads, checked.pads);
        assert!(FieldScript::decode(br#"{"pads":[[1,2,3]]}"#, &stamp).is_err());
        for (field, value) in [
            ("protocol", serde_json::json!(65535)),
            ("timing_revision", "stale".into()),
            ("policy_digest", "a".repeat(64).into()),
            ("raw_file_key", "b".repeat(12).into()),
        ] {
            let mut bad = script.clone();
            bad["timing_stamp"][field] = value;
            assert!(
                FieldScript::decode(bad.to_string().as_bytes(), &stamp).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn typed_script_is_nonempty_and_preserves_edges() {
        for bad in [
            "[]",
            "[[65536,0,0]]",
            "[[0,-129,0]]",
            "[[0,0,128]]",
            "[[1,2]]",
        ] {
            assert!(FieldScript::parse(bad.as_bytes()).is_err());
        }
        let pads = FieldScript::parse(b"[[65535,-128,127],[0,0,0]]").unwrap();
        assert_eq!(pads.fields(), 2);
        assert_eq!(pads.pads[0], (65535, -128, 127));
    }

    #[cfg(unix)]
    #[test]
    fn only_completed_fields_advance_the_pad_and_cpu_vector() {
        let script = FieldScript::parse(b"[[32768,-20,8],[1,2,3]]").unwrap();
        let mut replay = script.install();
        let read = replay.pad.clone();
        let first = ContInput {
            button: 32768,
            stick_x: -20,
            stick_y: 8,
        };
        {
            let _interrupted = replay.begin();
            assert_eq!(read.get(), first);
        }
        assert!(replay.cpu_ns().is_empty());
        let sample = replay.begin();
        assert_eq!(read.get(), first);
        assert_eq!(read.get(), first);
        sample.finish(1);
        let sample = replay.begin();
        assert_eq!(
            read.get(),
            ContInput {
                button: 1,
                stick_x: 2,
                stick_y: 3
            }
        );
        sample.finish(1);
        assert_eq!(replay.cpu_ns().len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn first_turn_after_vi_uses_the_next_pad() {
        fn64_abi::load_rom(Vec::new());
        crate::tests::configure_test_vi();
        crate::tests::install_boundary_render_backend();
        let mut replay = FieldScript::parse(b"[[1,0,0],[2,0,0]]").unwrap().install();
        let port = replay.pad.clone();
        let mut drain = crate::GuestDrain::default();
        let initial = fn64_abi::device_trace_summary().vi_interrupts;
        let mut reads = Vec::new();
        for _ in 0..2 {
            let delta = pump_to_vi(&mut drain, Some(&mut replay), |step| {
                if step == 1 {
                    let edge = fn64_abi::device_trace_summary().vi_interrupts - initial;
                    reads.push((edge, port.get().button));
                }
                false
            });
            assert_eq!(delta.unwrap().delta_vi, 1);
        }
        assert_eq!(reads, [(0, 1), (1, 2)]);
    }

    /// A replay whose guest has not started VI by the first pump (field 0
    /// under HostKernel) keeps pumping that field instead of asserting.
    #[cfg(unix)]
    #[test]
    fn a_late_vi_start_stays_in_the_first_field() {
        fn64_abi::load_rom(Vec::new());
        crate::tests::install_boundary_render_backend();
        let mut replay = FieldScript::parse(b"[[1,0,0]]").unwrap().install();
        let mut drain = crate::GuestDrain::default();
        let mut vi_started_at_step = None;
        let pump = pump_to_vi(&mut drain, Some(&mut replay), |step| {
            if step > 1 && vi_started_at_step.is_none() {
                crate::tests::configure_test_vi();
                vi_started_at_step = Some(step);
            }
            false
        });
        assert_eq!(
            vi_started_at_step,
            Some(2),
            "the first pump ended without a VI edge"
        );
        assert_eq!(pump.unwrap().delta_vi, 1);
        assert_eq!(replay.cpu_ns().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    #[should_panic(expected = "the guest never started VI")]
    fn a_vi_that_never_starts_fails_the_replay_loudly() {
        fn64_abi::load_rom(Vec::new());
        crate::tests::install_boundary_render_backend();
        let mut replay = FieldScript::parse(b"[[0,0,0]]").unwrap().install();
        let mut drain = crate::GuestDrain::default();
        let _ = pump_to_vi(&mut drain, Some(&mut replay), |_| false);
    }

    #[cfg(unix)]
    #[test]
    #[should_panic(expected = "one VI per pump")]
    fn missing_vi_cannot_advance_a_script() {
        FieldScript::parse(b"[[0,0,0]]")
            .unwrap()
            .install()
            .begin()
            .finish(0);
    }

    #[test]
    fn no_delivery_differs_from_repeated_pixels() {
        let mut d = Deliveries::default();
        assert_eq!(d.drain(0), None);
        assert_eq!(d.observe(0, (0, 0), &[]), 0);
        assert_eq!(d.unique, 0);
        let pixels = [0, 0, 0, 255, 255, 255, 255, 255];
        let first = d.observe(1, (2, 1), &pixels);
        assert_eq!(d.drain(2), None);
        assert_eq!(first, d.observe(3, (2, 1), &pixels));
        assert_eq!(d.unique, 1);
        assert_eq!(d.first_nonuniform, Some(1));
        assert_eq!(delivery_hash(None), None);
        assert_eq!(delivery_hash(Some(0)).as_deref(), Some("0000000000000000"));
        assert_eq!(fnv1a_64(b"hello"), 0xa430d84680aabd0b);
    }
}
