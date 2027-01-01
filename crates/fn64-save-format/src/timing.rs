//! Timing-policy compatibility table for released save formats (Spec R4 §5.4).
//!
//! Released saves record the CPU clock name and RDP retirement policy name that
//! created them. A future timing improvement must never break a released save:
//! - Same clock + same policy -> exact load (preserves `predecessor` and cache tags).
//! - Different released clock or policy on a default-policy live session ->
//!   load under the current timing, keeping CPU/memory/devices/cache tags and
//!   clearing `predecessor` to `None`.
//! - A live session running a non-default developer timing switch still refuses
//!   a mismatched save, preserving developer determinism experiments.

/// Active default CPU clock identifier in fn64 (`TimingRevision::Block`).
pub const CURRENT_DEFAULT_CLOCK: &str = "block-v3";

/// Active default RDP retirement policy identifier (`RdpRetirementPolicyId::WorkV3`).
pub const CURRENT_DEFAULT_RDP_POLICY: &str = "fn64.rdp-retirement.work.v3";

/// Classification of a known CPU clock identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockRuleKind {
    /// Shipping / released default clock that may be adapted across releases.
    ReleasedDefault,
    /// Developer-switch clock (e.g. `issue-v2`). Still has an explicit rule so
    /// saves produced under it are classified rather than silently rejected.
    DeveloperClock,
}

/// Compatibility rule for one CPU clock identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockCompatRule {
    pub name: &'static str,
    pub kind: ClockRuleKind,
    /// Whether saves created under this clock can adapt onto a newer default
    /// clock by clearing `predecessor` while preserving cache tags.
    pub adaptable_to_default: bool,
}

/// Classification of a known RDP retirement policy identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RdpPolicyRuleKind {
    /// Shipping / released default policy (or historical released default).
    ReleasedDefault,
    /// Non-default compatibility or preview policy.
    NonDefaultPolicy,
}

/// Compatibility rule for one RDP retirement policy identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdpPolicyCompatRule {
    pub name: &'static str,
    pub kind: RdpPolicyRuleKind,
    pub adaptable_to_default: bool,
}

/// Every CPU clock name ever shipped or recognized by this build.
/// Every name listed in `RELEASED_CLOCK_NAMES` MUST appear here.
pub const KNOWN_CLOCK_RULES: &[ClockCompatRule] = &[
    ClockCompatRule {
        name: "block-v1",
        kind: ClockRuleKind::ReleasedDefault,
        adaptable_to_default: true,
    },
    ClockCompatRule {
        name: "block-v2",
        kind: ClockRuleKind::ReleasedDefault,
        adaptable_to_default: true,
    },
    ClockCompatRule {
        name: "block-v3",
        kind: ClockRuleKind::ReleasedDefault,
        adaptable_to_default: true,
    },
    ClockCompatRule {
        name: "issue-v2",
        kind: ClockRuleKind::DeveloperClock,
        adaptable_to_default: false,
    },
];

/// Every RDP retirement policy name ever shipped or recognized by this build.
/// Every name listed in `RELEASED_RDP_POLICY_NAMES` MUST appear here.
pub const KNOWN_RDP_POLICY_RULES: &[RdpPolicyCompatRule] = &[
    RdpPolicyCompatRule {
        name: "fn64.rdp-retirement.compatibility.v1",
        kind: RdpPolicyRuleKind::ReleasedDefault,
        adaptable_to_default: true,
    },
    RdpPolicyCompatRule {
        name: "fn64.rdp-retirement.compatibility.v2",
        kind: RdpPolicyRuleKind::ReleasedDefault,
        adaptable_to_default: true,
    },
    RdpPolicyCompatRule {
        name: "fn64.rdp-retirement.work.v3",
        kind: RdpPolicyRuleKind::ReleasedDefault,
        adaptable_to_default: true,
    },
    RdpPolicyCompatRule {
        name: "fn64.rdp-retirement.released.v4",
        kind: RdpPolicyRuleKind::NonDefaultPolicy,
        adaptable_to_default: true,
    },
];

/// Clock names that appeared in released saves and must forever retain a rule.
/// Starts with the current default; entries are append-only once released.
pub const RELEASED_CLOCK_NAMES: &[&str] = &["block-v3"];

/// RDP retirement policy names that appeared in released saves and must forever
/// retain a rule. Append-only once released.
pub const RELEASED_RDP_POLICY_NAMES: &[&str] = &["fn64.rdp-retirement.work.v3"];

/// Outcome of checking a save's recorded timing names against a live session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimingResolution {
    /// Exact match on both CPU clock and RDP retirement policy. Keep `predecessor`.
    Exact,
    /// Saved timing differs from the live default timing, and both saved names
    /// are covered by adaptable rules. Keep CPU, memory, devices, and cache tags;
    /// reset `predecessor` to `None`.
    AdaptToCurrent {
        reset_predecessor: bool,
        from_clock: String,
        from_rdp_policy: String,
    },
}

/// Refusal reason when timing policies are incompatible.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TimingCompatError {
    #[error("unknown saved CPU clock '{0}' has no compatibility rule")]
    UnknownClock(String),
    #[error("unknown saved RDP retirement policy '{0}' has no compatibility rule")]
    UnknownRdpPolicy(String),
    #[error(
        "save made with CPU clock '{saved_clock}' / RDP policy '{saved_rdp_policy}' cannot load \
         under non-default live timing switch ('{live_clock}' / '{live_rdp_policy}')"
    )]
    NonDefaultLiveSwitch {
        saved_clock: String,
        saved_rdp_policy: String,
        live_clock: String,
        live_rdp_policy: String,
    },
    #[error("save made with non-adaptable developer clock '{0}' cannot adapt to '{1}'")]
    NonAdaptableClock(String, String),
    #[error("save made with non-adaptable RDP policy '{0}' cannot adapt to '{1}'")]
    NonAdaptableRdpPolicy(String, String),
}

pub fn clock_rule(name: &str) -> Option<ClockCompatRule> {
    KNOWN_CLOCK_RULES.iter().copied().find(|r| r.name == name)
}

pub fn rdp_policy_rule(name: &str) -> Option<RdpPolicyCompatRule> {
    KNOWN_RDP_POLICY_RULES
        .iter()
        .copied()
        .find(|r| r.name == name)
}

/// Resolve how a save recorded with `(saved_clock, saved_rdp_policy)` loads on a
/// live session running `(live_clock, live_rdp_policy)`.
pub fn resolve_timing_compatibility(
    saved_clock: &str,
    saved_rdp_policy: &str,
    live_clock: &str,
    live_rdp_policy: &str,
    live_non_default_dev_switch: bool,
) -> Result<TimingResolution, TimingCompatError> {
    let clock_r =
        clock_rule(saved_clock).ok_or_else(|| TimingCompatError::UnknownClock(saved_clock.into()))?;
    let rdp_r = rdp_policy_rule(saved_rdp_policy)
        .ok_or_else(|| TimingCompatError::UnknownRdpPolicy(saved_rdp_policy.into()))?;

    if saved_clock == live_clock && saved_rdp_policy == live_rdp_policy {
        return Ok(TimingResolution::Exact);
    }

    if live_non_default_dev_switch {
        return Err(TimingCompatError::NonDefaultLiveSwitch {
            saved_clock: saved_clock.to_owned(),
            saved_rdp_policy: saved_rdp_policy.to_owned(),
            live_clock: live_clock.to_owned(),
            live_rdp_policy: live_rdp_policy.to_owned(),
        });
    }

    if saved_clock != live_clock && !clock_r.adaptable_to_default {
        return Err(TimingCompatError::NonAdaptableClock(
            saved_clock.to_owned(),
            live_clock.to_owned(),
        ));
    }

    if saved_rdp_policy != live_rdp_policy && !rdp_r.adaptable_to_default {
        return Err(TimingCompatError::NonAdaptableRdpPolicy(
            saved_rdp_policy.to_owned(),
            live_rdp_policy.to_owned(),
        ));
    }

    Ok(TimingResolution::AdaptToCurrent {
        reset_predecessor: true,
        from_clock: saved_clock.to_owned(),
        from_rdp_policy: saved_rdp_policy.to_owned(),
    })
}

/// Gate check (Spec R4 §5.4): verify every released clock and RDP policy name
/// has an explicit rule in this build.
pub fn verify_all_released_timing_rules_present() -> Result<(), String> {
    for &clock in RELEASED_CLOCK_NAMES {
        if clock_rule(clock).is_none() {
            return Err(format!("missing timing rule for released clock '{clock}'"));
        }
    }
    for &policy in RELEASED_RDP_POLICY_NAMES {
        if rdp_policy_rule(policy).is_none() {
            return Err(format!(
                "missing timing rule for released RDP policy '{policy}'"
            ));
        }
    }
    Ok(())
}
