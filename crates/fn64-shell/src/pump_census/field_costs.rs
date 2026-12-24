//! Per-field lab output. See docs/PERF-RECORDER.md.

use fn64_runtime::field_costs::{
    self, Breakdown, Cost, Field, Picture, Video, BUCKET_NAMES, PICTURE_NAMES, SOUND_NAMES,
};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Rows {
    rows: Vec<Row>,
    deadline: Option<(u64, u64)>,
}

struct Row {
    field: Field,
    prepare: Video,
    window: Video,
    end_ns: u64,
    deadline_ns: u64,
    deadline: Option<(u64, u64)>,
}

impl Rows {
    pub fn before(&mut self, limit: usize) {
        if self.rows.capacity() == 0 {
            self.rows.reserve(limit);
        }
        field_costs::begin(fn64_abi::thread_cpu_time);
    }

    pub fn deadline(&mut self, at: u64, budget: Duration) {
        self.deadline = Some((at, budget.as_nanos() as u64));
    }

    pub fn after(&mut self, origin: Instant, end: Instant, deadline: Instant) {
        self.rows.push(Row {
            field: field_costs::finish(),
            prepare: Video::default(),
            window: Video::default(),
            end_ns: end.saturating_duration_since(origin).as_nanos() as u64,
            deadline_ns: deadline.saturating_duration_since(origin).as_nanos() as u64,
            deadline: self.deadline.take(),
        });
    }

    pub fn prepared(&mut self, index: usize, costs: Video) {
        self.rows[index].prepare.add(&costs);
    }

    pub fn presented(&mut self, index: usize, costs: Video) {
        self.rows[index].window.add(&costs);
    }

    pub fn report(&self, samples: &[super::PumpSample]) {
        assert_eq!(self.rows.len(), samples.len());
        for (index, (row, sample)) in self.rows.iter().zip(samples).enumerate() {
            println!("[field-cost-v1] {}", row.json(index, sample.wall_ns));
        }
    }
}

fn cost(value: Cost) -> Value {
    let valid = value.samples > 0 && value.missing == 0;
    json!({
        "calls": value.calls,
        "wall_ns": value.wall_ns,
        "samples": value.samples,
        "sampled_wall_ns": valid.then_some(value.sampled_wall_ns),
        "cpu_ns": valid.then_some(value.cpu_ns),
        "missing_intervals": value.missing,
    })
}

fn breakdown<const N: usize>(value: &Breakdown<N>, names: [&str; N]) -> Value {
    let mut fields = Map::new();
    fields.insert("total".into(), cost(value.enclosing));
    for (name, part) in names.into_iter().zip(value.parts) {
        if part.calls > 0 {
            fields.insert(name.into(), cost(part));
        }
    }
    Value::Object(fields)
}

fn video(value: &Video) -> Value {
    if value.time.enclosing.calls == 0 {
        return Value::Null;
    }
    let mut result = breakdown(&value.time, PICTURE_NAMES);
    result["upload_bytes"] = json!(value.upload_bytes);
    result["host_fallbacks"] = json!(value.host_fallbacks);
    result
}

impl Row {
    fn json(&self, index: usize, pump_ns: u64) -> Value {
        let mut sound = Map::new();
        for (i, name) in BUCKET_NAMES.into_iter().enumerate() {
            let mut stats = breakdown(&self.field.audio[i], SOUND_NAMES);
            stats["steps"] = json!(self.field.steps[i]);
            stats["sampled_steps"] = json!(self.field.sampled_steps[i]);
            sound.insert(name.into(), stats);
        }
        json!({
            "index": index,
            "pump_ns": pump_ns,
            "end_ns": self.end_ns,
            "deadline_ns": self.deadline_ns,
            "deadline_cycle": self.deadline.map(|d| d.0),
            "budget_ns": self.deadline.map(|d| d.1),
            "vi": video(&self.field.video),
            "prepare": video(&self.prepare),
            "window": video(&self.window),
            "sound": sound,
        })
    }
}

/// Presentation runs outside pump accounting and on two different threads.
/// Attribute each observation to the preparing pump, even after a delayed report.
pub(crate) struct Capture(Option<field_costs::Span>);

impl Capture {
    pub fn start(stage: Picture) -> Self {
        field_costs::begin(fn64_abi::thread_cpu_time);
        Self(field_costs::picture(stage))
    }

    pub fn finish(mut self) -> Video {
        drop(self.0.take());
        field_costs::finish().video
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(span) = self.0.take() {
            drop(span);
            field_costs::finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_window_preserves_empty_fields_and_delayed_presentation_by_origin() {
        let mut rows = Rows::default();
        let start = Instant::now();
        for i in 0..600 {
            rows.before(600);
            if i == 0 {
                drop(field_costs::picture(Picture::Filter));
            }
            rows.deadline(i + 1, Duration::from_millis(16));
            let end = start + Duration::from_millis(16 * (i + 1));
            rows.after(start, end, end);
        }
        let capture = Capture::start(Picture::Window);
        drop(field_costs::upload(256));
        rows.presented(0, capture.finish());
        assert_eq!(rows.rows.len(), 600);
        let first = rows.rows[0].json(0, 1);
        let last = rows.rows[599].json(599, 2);
        assert_eq!(first["vi"]["cpu_filter"]["calls"], 1);
        assert_eq!(first["window"]["upload_bytes"], 256);
        assert_eq!(last["deadline_cycle"], 600);
        assert!(last["window"].is_null() && last["vi"].is_null());
        assert_eq!(last["sound"]["paced_audio_suspended"]["total"]["calls"], 0);
        assert!(last["sound"]["paced_audio_terminal"]["total"]["cpu_ns"].is_null());
    }
}
