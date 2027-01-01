/// Registration and journal consumers retain the original order and duplicates.
/// Only overlap queries use the sorted (start, largest end so far) pairs.
#[derive(Default)]
pub(super) struct ExecutableRanges<const BOUNDARY_SLOT: u8 = 0> {
    registered: Vec<(u32, u32)>,
    prefix: Vec<(u32, u32)>,
}

impl<const BOUNDARY_SLOT: u8> ExecutableRanges<BOUNDARY_SLOT> {
    pub(super) const fn new() -> Self {
        Self {
            registered: Vec::new(),
            prefix: Vec::new(),
        }
    }

    pub(super) fn registered(&self) -> &[(u32, u32)] {
        &self.registered
    }

    #[inline]
    pub(super) fn bounds(&self) -> (u32, u32) {
        let Some(&(_, max_end)) = self.prefix.last() else {
            return (0, 0);
        };
        (self.prefix[0].0, max_end)
    }

    pub(super) fn clear(&mut self) {
        self.registered.clear();
        self.prefix.clear();
        if BOUNDARY_SLOT != 0 {
            super::publish_guest_write_boundary_ranges_from(BOUNDARY_SLOT, &self.registered, (0, 0));
        }
    }

    pub(super) fn extend(&mut self, ranges: impl IntoIterator<Item = (u32, u32)>) {
        self.registered.extend(ranges);
        self.prefix.clone_from(&self.registered);
        self.prefix.sort_unstable();
        let mut max_end = 0;
        for (_, end) in &mut self.prefix {
            max_end = max_end.max(*end);
            *end = max_end;
        }
        if BOUNDARY_SLOT != 0 {
            super::publish_guest_write_boundary_ranges_from(
                BOUNDARY_SLOT,
                &self.registered,
                self.bounds(),
            );
        }
    }

    #[inline]
    pub(super) fn overlaps(&self, start: u32, end: u32) -> bool {
        let Some(&(_, max_end)) = self.prefix.last() else {
            return false;
        };
        if start >= max_end || end <= self.prefix[0].0 {
            return false;
        }
        // Every candidate starts before end. Among those, at least one
        // must extend strictly beyond start, even with nested registrations.
        let count = self.prefix.partition_point(|&(lo, _)| lo < end);
        self.prefix[count - 1].1 > start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_matches_linear_scan_after_each_registration_and_reset() {
        let mut ranges = ExecutableRanges::<0>::new();
        let mut registered = Vec::new();
        for range in [
            (4096, 4110),
            (9, 48),
            (12, 13),
            (52, 60),
            (1, 4),
            (0, 1),
            (0, 1),
            (64, 67),
            (u32::MAX - 4, u32::MAX),
        ] {
            registered.push(range);
            ranges.extend([range]);
            assert_eq!(ranges.registered(), registered);
            for base in [0u32, 4040, u32::MAX - 96] {
                for i in 0..=96 {
                    let start = base + i;
                    for len in [0, 1, 2, 3, 4, 8, 16, 47, 60, 4094, 4096, 4097, u32::MAX] {
                        let end = start.saturating_add(len);
                        let linear = registered.iter().any(|&(lo, hi)| start < hi && end > lo);
                        assert_eq!(
                            ranges.overlaps(start, end),
                            linear,
                            "{start}..{end} after {range:?}"
                        );
                    }
                }
            }
        }
        ranges.clear();
        assert!(!ranges.overlaps(4096, 4100));
        ranges.extend([(8192, 8200)]);
        assert!(!ranges.overlaps(4096, 4100));
        assert!(ranges.overlaps(8191, 8193));
    }
}
