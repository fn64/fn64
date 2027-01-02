//! A request observes the normal frame pump. It never steps the CPU, drains
//! a DMA, settles flash, or rewinds a failed attempt.
use super::{SaveBlocker, SaveStateError};
use fn64_abi::{save_moment_census::field_ordinal, save_state::clean_frame_blocker};
use std::time::{Duration, Instant};

const FIELD_LIMIT: u64 = 300;
const WALL_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct CaptureWait {
    started: Instant,
    field: u64,
}

impl Default for CaptureWait {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            field: field_ordinal(),
        }
    }
}

impl CaptureWait {
    pub fn ready(&self) -> Result<bool, SaveStateError> {
        self.observe(
            field_ordinal(),
            self.started.elapsed(),
            clean_frame_blocker(),
        )
    }

    fn observe(
        &self,
        ordinal: u64,
        elapsed: Duration,
        blocker: Option<SaveBlocker>,
    ) -> Result<bool, SaveStateError> {
        let fields = ordinal.wrapping_sub(self.field);
        if let Some(reason @ SaveBlocker::Unsupported(_)) = blocker {
            return Err(reason.into());
        }
        if elapsed >= WALL_LIMIT
            || fields > FIELD_LIMIT
            || (fields == FIELD_LIMIT && blocker.is_some())
        {
            return Err(SaveStateError::CaptureTimeout { fields });
        }
        Ok(blocker.is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_timeout_counts_crossed_vi_and_wall_time_independently() {
        let wait = CaptureWait::default();
        let busy = Some(SaveBlocker::Busy("pending PI"));
        for n in 0..FIELD_LIMIT {
            assert!(!wait.observe(wait.field + n, Duration::ZERO, busy).unwrap());
        }
        assert!(matches!(
            wait.observe(wait.field + 300, Duration::ZERO, busy),
            Err(SaveStateError::CaptureTimeout { fields: 300 })
        ));
        assert!(wait
            .observe(wait.field + 300, Duration::ZERO, None)
            .unwrap());
        assert!(matches!(
            wait.observe(wait.field, WALL_LIMIT, busy),
            Err(SaveStateError::CaptureTimeout { fields: 0 })
        ));
    }
}
