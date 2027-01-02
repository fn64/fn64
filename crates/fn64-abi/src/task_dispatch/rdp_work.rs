//! The policy that sets RDP completion times, and the work it charges for.
//!
//! The policy is fixed for the process. It moves guest time, so replay stamps
//! and peers bind it ([`rdp_retirement_policy`]).
//!
//! What a primitive costs depends on modes and a scissor that an earlier list
//! may have set. Every command the RDP gets is therefore counted here, in
//! order, also on routes whose completion time does not use the cost.

use std::cell::Cell;
use std::sync::OnceLock;

use fn64_render::{RawRdpScan, RdpRetirementModel, RdpRetirementPolicyId, RdpWork, RdpWorkWalker};

use super::rdp_cost_shadow;

thread_local! {
    static WALKER: Cell<RdpWorkWalker> = const { Cell::new(RdpWorkWalker::new()) };
    #[cfg(any(test, feature = "render-test-support"))]
    static TEST_POLICY: Cell<Option<RdpRetirementPolicyId>> = const { Cell::new(None) };
}

/// The policy of this process: `FN64_RDP_RETIREMENT_POLICY`, by its stable
/// name, or [`RdpRetirementPolicyId::DEFAULT`].
pub fn rdp_retirement_policy() -> RdpRetirementPolicyId {
    static POLICY: OnceLock<RdpRetirementPolicyId> = OnceLock::new();
    #[cfg(any(test, feature = "render-test-support"))]
    if let Some(policy) = TEST_POLICY.get() {
        return policy;
    }
    *POLICY.get_or_init(|| {
        parse_policy(crate::diag_env::diag_env("FN64_RDP_RETIREMENT_POLICY").as_deref())
            .unwrap_or_else(|error| panic!("{error}"))
    })
}

fn parse_policy(name: Option<&str>) -> Result<RdpRetirementPolicyId, String> {
    match name {
        None | Some("") => Ok(RdpRetirementPolicyId::DEFAULT),
        Some(name) => RdpRetirementPolicyId::from_name(name).ok_or_else(|| {
            let known = RdpRetirementPolicyId::ALL.map(RdpRetirementPolicyId::as_str);
            format!("FN64_RDP_RETIREMENT_POLICY={name:?} is not one of {known:?}")
        }),
    }
}

fn charged() -> bool {
    matches!(rdp_retirement_policy().model(), RdpRetirementModel::Work(_))
}

/// The work of one RDP task while its commands are being dispatched.
pub(crate) struct TaskWork(RdpWork);

impl TaskWork {
    /// `None` when nothing uses the count, so callers copy no commands for it.
    pub(crate) fn begin() -> Option<Self> {
        (charged() || rdp_cost_shadow::armed()).then(|| Self(RdpWork::default()))
    }

    /// Count the next commands the RDP gets. They must be whole: a cut command
    /// is parked before dispatch and arrives here once, with its last bytes.
    pub(crate) fn count(&mut self, words: &[u32]) {
        self.count_with_planner(words, None, |_| 0);
    }

    pub(crate) fn count_with_planner(
        &mut self,
        words: &[u32],
        planner: Option<&mut fn64_render::BatchRunPlanner>,
        released: impl FnMut(usize) -> u64,
    ) {
        let mut walker = WALKER.get();
        let scan = match planner {
            Some(planner) if rdp_retirement_policy() == RdpRetirementPolicyId::ReleasedV4 => {
                planner.walk_released(&mut walker, words, self.0, released)
            }
            Some(planner) => planner.walk(&mut walker, words, self.0),
            None => walker.walk(words),
        }
        .unwrap_or_else(|error| panic!("RDP work count: {error}"));
        WALKER.set(walker);
        match scan {
            RawRdpScan::Complete(work) => self.0 = self.0.merge(work),
            RawRdpScan::Incomplete { command_start, .. } => panic!(
                "RDP work count: a dispatched stream ends inside the command at byte {command_start:#x}"
            ),
        }
    }

    pub(crate) fn total(&self) -> RdpWork {
        self.0
    }
}

/// The drawing state the next command list starts from. It is followed only
/// while something counts work.
pub(crate) fn drawing_state() -> RdpWorkWalker {
    WALKER.get()
}

/// The same under a policy that charges for work. Under any other it cannot
/// affect the guest.
pub(crate) fn charged_drawing_state() -> Option<RdpWorkWalker> {
    charged().then(drawing_state)
}

/// Continue from a loaded state.
#[cfg(feature = "recomp-rs")]
pub(crate) fn set_drawing_state(state: RdpWorkWalker) {
    WALKER.set(state);
}

/// A new session has drawn nothing. Draws before the game sets its modes count
/// as unsized.
pub(crate) fn forget_drawing_state() {
    WALKER.set(RdpWorkWalker::new());
}

/// Choose this test thread's policy.
#[cfg(any(test, feature = "render-test-support"))]
pub(crate) fn set_test_policy(policy: RdpRetirementPolicyId) {
    TEST_POLICY.set(Some(policy));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_is_named_exactly_or_left_to_the_default() {
        assert_eq!(parse_policy(None), Ok(RdpRetirementPolicyId::DEFAULT));
        assert_eq!(parse_policy(Some("")), Ok(RdpRetirementPolicyId::DEFAULT));
        for policy in RdpRetirementPolicyId::ALL {
            assert_eq!(parse_policy(Some(policy.as_str())), Ok(policy));
        }
        let error = parse_policy(Some("work.v3")).unwrap_err();
        assert!(error.contains("fn64.rdp-retirement.work.v3"), "{error}");
    }

    const MODES: [u32; 4] = [0x2f00_0000, 0, 0x2d00_0000, 1280 << 12 | 960];
    /// 8 rows of 10 pixels.
    const RECTANGLE: [u32; 2] = [0x3600_0000 | 40 << 12 | 32, 0];

    #[test]
    fn work_is_counted_only_for_a_policy_that_charges_it_and_state_outlives_a_task() {
        set_test_policy(RdpRetirementPolicyId::CompatibilityV2);
        assert!(TaskWork::begin().is_none());
        assert_eq!(charged_drawing_state(), None);

        set_test_policy(RdpRetirementPolicyId::WorkV3);
        TaskWork::begin().unwrap().count(&MODES);
        let mut later = TaskWork::begin().unwrap();
        later.count(&RECTANGLE);
        assert_eq!(later.total().one_cycle_pixels, 80);
        assert_ne!(charged_drawing_state(), Some(RdpWorkWalker::new()));

        crate::task_dispatch::reset_task_dispatch_for_session();
        assert_eq!(charged_drawing_state(), Some(RdpWorkWalker::new()));
        let mut unknown = TaskWork::begin().unwrap();
        unknown.count(&RECTANGLE);
        assert_eq!(unknown.total().one_cycle_pixels, 0);
        assert_eq!(unknown.total().unsized_commands, 1);
    }
}
