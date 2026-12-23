//! Extrema of sliding one-second progress. Piecewise-linear progress can
//! change slope when either endpoint of a window crosses a sample.

use super::{HISTORY, SECOND};
use serde::Serialize;
use std::collections::VecDeque;

#[derive(Clone, Copy)]
struct Point {
    at: u64,
    cycle: u64,
}

impl Point {
    fn interpolate(self, next: Self, at: u64) -> f64 {
        let fraction = (at - self.at) as f64 / (next.at - self.at) as f64;
        self.cycle as f64 + fraction * (next.cycle - self.cycle) as f64
    }
}

#[derive(Clone, Copy, Serialize)]
struct Rate {
    end_ns: u64,
    ratio: f64,
    outside_native_share: &'static str,
}

impl Rate {
    fn new(end_ns: u64, wall_ns: u64, cycles: f64) -> Self {
        Self {
            end_ns,
            ratio: cycles * SECOND as f64 / (wall_ns as f64 * fn64_runtime::CPU_CLOCK_HZ as f64),
            outside_native_share: "unknown",
        }
    }
}

#[derive(Serialize)]
pub(super) struct Progress {
    #[serde(skip)]
    first: Option<Point>,
    #[serde(skip)]
    points: VecDeque<Point>,
    #[serde(skip)]
    wall_ns: u64,
    #[serde(skip)]
    cycles: u64,
    pub loads: u64,
    run: Option<Rate>,
    slowest_second: Option<Rate>,
    fastest_second: Option<Rate>,
    pub max_completion_gap_ns: Option<u64>,
    pub discontinuity: bool,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            first: None,
            points: VecDeque::with_capacity(HISTORY),
            wall_ns: 0,
            cycles: 0,
            loads: 0,
            run: None,
            slowest_second: None,
            fastest_second: None,
            max_completion_gap_ns: None,
            discontinuity: false,
        }
    }

    #[cfg(any(not(fn64_game_linked), test))]
    pub fn loaded(&mut self) {
        self.points.clear();
        self.first = None;
        self.loads += 1;
    }

    pub fn slowest_end(&self) -> Option<u64> {
        self.slowest_second.map(|s| s.end_ns)
    }

    fn observe(&mut self, at: u64, cycles: f64) {
        let rate = Rate::new(at, SECOND, cycles);
        if self.slowest_second.is_none_or(|s| rate.ratio < s.ratio) {
            self.slowest_second = Some(rate);
        }
        if self.fastest_second.is_none_or(|s| rate.ratio > s.ratio) {
            self.fastest_second = Some(rate);
        }
    }

    pub fn complete(&mut self, at: u64, cycle: u64, completion_gap: Option<u64>) {
        let now = Point { at, cycle };
        let Some(&prev) = self.points.back() else {
            self.first = Some(now);
            self.points.push_back(now);
            return;
        };
        if self.discontinuity {
            return;
        }
        if at <= prev.at || cycle < prev.cycle || self.points.len() == HISTORY {
            self.discontinuity = true;
            self.run = None;
            self.slowest_second = None;
            self.fastest_second = None;
            return;
        }
        self.max_completion_gap_ns = self.max_completion_gap_ns.max(completion_gap);
        self.wall_ns += at - prev.at;
        self.cycles += cycle - prev.cycle;
        self.run = Some(Rate::new(at, self.wall_ns, self.cycles as f64));
        let first = self.first.unwrap();
        self.points.push_back(now);
        if at - first.at < SECOND {
            return;
        }
        while self.points[1].at <= at - SECOND {
            self.points.pop_front();
            let left = self.points[0];
            let end = left.at + SECOND;
            self.observe(end, prev.interpolate(now, end) - left.cycle as f64);
        }
        if prev.at - first.at < SECOND {
            let end = first.at + SECOND;
            self.observe(end, prev.interpolate(now, end) - first.cycle as f64);
        }
        let start = self.points[0].interpolate(self.points[1], at - SECOND);
        self.observe(at, cycle as f64 - start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifted_boundaries_and_whole_session_survive_wrap() {
        let mut p = Progress::new();
        let hz = fn64_runtime::CPU_CLOCK_HZ as u64;
        p.complete(0, 0, None);
        p.complete(SECOND / 2, hz / 2, Some(SECOND / 2));
        p.complete(SECOND * 2, hz, Some(SECOND * 3 / 2));
        for i in 1..1000 {
            p.complete(
                SECOND * 2 + i * SECOND / 50,
                hz + i * hz / 50,
                Some(SECOND / 50),
            );
        }
        let slowest = p.slowest_second.unwrap();
        assert!((slowest.ratio - 1. / 3.).abs() < 1e-9);
        assert_eq!(p.max_completion_gap_ns, Some(SECOND * 3 / 2));
        assert!(p.run.unwrap().ratio < 0.96);
        assert_eq!(p.fastest_second.unwrap().ratio, 1.);
        p.complete(SECOND * 23, 1, Some(SECOND));
        assert!(p.discontinuity && p.run.is_none() && p.slowest_second.is_none());
    }
}
