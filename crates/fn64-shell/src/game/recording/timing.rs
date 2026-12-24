//! Host observations only. The recording writer already hashes the actual post-VI bytes.
use super::{Duration, Instant, Serialize, LIMIT};
use fn64_runtime::CPU_CLOCK_HZ;

struct Completion {
    at: Instant,
    cycle: u64,
    row: usize,
    shown: bool,
}

pub(super) struct Timing {
    points: Vec<Completion>,
}

#[derive(Serialize)]
pub(super) struct Report {
    elapsed_ns: u64,
    whole_seconds: u64,
    full_speed_seconds: u64,
    worst_second_ratio: Option<f64>,
    longest_gap_ns: u64,
    new_pictures_per_second: f64,
}

impl Timing {
    pub(super) fn new() -> Self {
        Self {
            points: Vec::with_capacity(LIMIT as usize),
        }
    }

    pub(super) fn complete(&mut self, at: Instant, cycle: u64, row: usize) {
        self.points.push(Completion {
            at,
            cycle,
            row,
            shown: false,
        });
    }

    // picture_at follows the payload through both mailboxes and repeated OS redraws.
    pub(super) fn submitted(&mut self, picture_at: Instant) {
        if let Ok(i) = self.points.binary_search_by_key(&picture_at, |p| p.at) {
            self.points[i].shown = true;
        }
    }

    pub(super) fn report(self, hashes: &[Option<u64>]) -> Option<Report> {
        let start = self.points.first()?.at;
        let elapsed = self.points.last()?.at.checked_duration_since(start)?;
        if elapsed.is_zero() {
            return None;
        }
        let mut longest = Duration::ZERO;
        let mut worst = None;
        let mut right = 0;
        let mut previous = self.points.first()?;
        let mut last_hash = None;
        let mut changes = 0;
        let mut full_speed_seconds = 0;
        let mut window = 0;
        let mut cycles = 0;
        for point in &self.points {
            let t = point.at.checked_duration_since(start)?;
            let gap = point.at.checked_duration_since(previous.at)?;
            longest = longest.max(gap);
            // A sliding window can lose completed cycles only when its left edge
            // crosses a completion. A stall credits no work until its end.
            let end = point.at + Duration::from_secs(1);
            if end <= self.points.last()?.at {
                while self.points.get(right + 1).is_some_and(|p| p.at <= end) {
                    right += 1;
                }
                let done = self.points[right].cycle.checked_sub(point.cycle)?;
                worst = Some(worst.unwrap_or(u64::MAX).min(done));
            }
            // Count cycles completed in (start, end]. Empty seconds get no credit.
            let bucket = t.saturating_sub(Duration::from_nanos(1)).as_secs();
            if bucket != window {
                cycles = 0;
                window = bucket;
            }
            let before = cycles;
            cycles += point.cycle.checked_sub(previous.cycle)?;
            const FULL: u64 = CPU_CLOCK_HZ * 98 / 100;
            if window < elapsed.as_secs() && before < FULL && cycles >= FULL {
                full_speed_seconds += 1;
            }
            if point.shown {
                if let Some(hash) = hashes[point.row] {
                    if last_hash.replace(hash) != Some(hash) {
                        changes += 1;
                    }
                }
            }
            previous = point;
        }
        Some(Report {
            elapsed_ns: elapsed.as_nanos() as u64,
            whole_seconds: elapsed.as_secs(),
            full_speed_seconds,
            worst_second_ratio: worst.map(|cycles| cycles as f64 / CPU_CLOCK_HZ as f64),
            longest_gap_ns: longest.as_nanos() as u64,
            new_pictures_per_second: f64::from(changes) / elapsed.as_secs_f64(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_and_catch_up_do_not_cancel_and_presentations_must_change() {
        let start = Instant::now();
        let mut timing = Timing::new();
        // Rows 0 and 1 completed before the paced loop. Row 4 never reached the window.
        for (i, second) in [0, 1, 3, 4].into_iter().enumerate() {
            let at = start + Duration::from_secs(second);
            timing.complete(at, second * CPU_CLOCK_HZ, i + 2);
            if i != 2 {
                timing.submitted(at);
                timing.submitted(at);
            }
        }
        let r = timing
            .report(&[None, None, Some(3), Some(3), Some(9), Some(4)])
            .unwrap();
        assert_eq!((r.full_speed_seconds, r.whole_seconds), (3, 4));
        assert_eq!(r.worst_second_ratio, Some(0.0));
        assert_eq!(r.longest_gap_ns, 2_000_000_000);
        assert_eq!(r.new_pictures_per_second, 0.5);
    }

    #[test]
    fn partial_tail_and_no_presents() {
        let now = Instant::now();
        let mut t = Timing::new();
        for (i, ms) in [0, 1000, 2000, 2500].into_iter().enumerate() {
            t.complete(
                now + Duration::from_millis(ms),
                [0, 98, 148, 248][i] * CPU_CLOCK_HZ / 100,
                i,
            );
        }
        let r = t.report(&[None; 4]).unwrap();
        assert_eq!((r.full_speed_seconds, r.whole_seconds), (1, 2));
        assert_eq!(r.worst_second_ratio, Some(0.5));
        assert_eq!(r.new_pictures_per_second, 0.0);
    }
}
