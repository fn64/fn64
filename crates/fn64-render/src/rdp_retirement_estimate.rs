//! Deterministic emulated-time cost of one raw-DPC task batch.
//!
//! **This is fn64 compatibility policy, not silicon timing.** No allowed
//! source publishes an RDP cycle formula (`docs/RDP-SILICON-VECTORS.md` has
//! no measured workload-to-deadline series). What the runtime needs is a DP
//! retirement instant that is a pure function of guest-visible workload, so a
//! host renderer finishing early or late can never move guest time. The
//! coefficients below are chosen to be monotone in every input and of a
//! plausible order of magnitude; changing them changes guest timing and must
//! be versioned as a new policy, never edited in place.
//!
//! Units: the policy accumulates RDP clocks and converts them to R4300 master
//! clocks (the device fabric's `Cycles`) by the public 62.5 MHz RDP /
//! 93.75 MHz CPU clock ratio, 3:2.
//!
//! The work policy is priced in [`RdpWorkModel`] under the same rules.

use crate::{RawRdpStructuralWorkload, RdpWorkModel};

/// Emulated R4300 master clocks, the device fabric's time unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RdpCpuCycles(u64);

impl RdpCpuCycles {
    pub const fn new(cycles: u64) -> Self {
        Self(cycles)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Everything the policy may depend on: exact wire structure plus the
/// declared TMEM-load and color-image write footprint of the batch's plans.
///
/// `declared_color_write_bytes` covers only commands that declare
/// render-target accesses (fill and texture rectangles). Raw triangles
/// declare none, so their cost is carried by the structural triangle count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RawDpcWorkloadInputs {
    structural: RawRdpStructuralWorkload,
    tmem_load_bytes: u64,
    declared_color_write_bytes: u64,
}

impl RawDpcWorkloadInputs {
    pub const fn new(
        structural: RawRdpStructuralWorkload,
        tmem_load_bytes: u64,
        declared_color_write_bytes: u64,
    ) -> Self {
        Self {
            structural,
            tmem_load_bytes,
            declared_color_write_bytes,
        }
    }

    pub const fn structural(self) -> RawRdpStructuralWorkload {
        self.structural
    }

    pub const fn tmem_load_bytes(self) -> u64 {
        self.tmem_load_bytes
    }

    pub const fn declared_color_write_bytes(self) -> u64 {
        self.declared_color_write_bytes
    }

    /// Sum two batch members' inputs.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            structural: self.structural.merge(other.structural),
            tmem_load_bytes: self.tmem_load_bytes.saturating_add(other.tmem_load_bytes),
            declared_color_write_bytes: self
                .declared_color_write_bytes
                .saturating_add(other.declared_color_write_bytes),
        }
    }
}

/// Stable, versioned identity for a simulation-affecting RDP retirement cost
/// policy. Replays and netplay handshakes bind this ID rather than anonymous
/// coefficients; any retune adds a new variant rather than editing an existing
/// policy in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RdpRetirementPolicyId {
    /// First compatibility policy (`RdpCostModel::COMPATIBILITY_V1`).
    CompatibilityV1,
    /// Triangle retune (`RdpCostModel::COMPATIBILITY_V2`).
    CompatibilityV2,
    /// Drawing work instead of a flat triangle charge (`RdpWorkModel::WORK_V3`).
    WorkV3,
    /// V3 prices with command availability at resolved RSP issue.
    ReleasedV4,
}

/// The frozen costs behind a policy, and so what a batch must be measured by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RdpRetirementModel {
    /// Priced from [`RawDpcWorkloadInputs`].
    Structural(&'static RdpCostModel),
    /// Priced from [`crate::RdpWork`], counted over the whole command history.
    Work(&'static RdpWorkModel),
}

impl RdpRetirementPolicyId {
    /// Active default policy used by the runtime.
    pub const DEFAULT: Self = Self::WorkV3;

    pub const ALL: [Self; 4] = [
        Self::CompatibilityV1,
        Self::CompatibilityV2,
        Self::WorkV3,
        Self::ReleasedV4,
    ];

    /// Stable wire/receipt identifier for handshake and replay headers.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CompatibilityV1 => "fn64.rdp-retirement.compatibility.v1",
            Self::CompatibilityV2 => "fn64.rdp-retirement.compatibility.v2",
            Self::WorkV3 => "fn64.rdp-retirement.work.v3",
            Self::ReleasedV4 => "fn64.rdp-retirement.released.v4",
        }
    }

    /// The policy with this [`Self::as_str`].
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|policy| policy.as_str() == name)
    }

    /// The name replay stamps and peers must bind. `None` for the policy that
    /// was in force before they named one, so their old bytes keep meaning it.
    pub fn stamp(self) -> Option<&'static str> {
        (self != Self::CompatibilityV2).then(|| self.as_str())
    }

    /// Frozen cost model bound to this policy identity.
    pub const fn model(self) -> RdpRetirementModel {
        match self {
            Self::CompatibilityV1 => {
                RdpRetirementModel::Structural(&RdpCostModel::COMPATIBILITY_V1)
            }
            Self::CompatibilityV2 => {
                RdpRetirementModel::Structural(&RdpCostModel::COMPATIBILITY_V2)
            }
            Self::WorkV3 | Self::ReleasedV4 => RdpRetirementModel::Work(&RdpWorkModel::WORK_V3),
        }
    }
}

/// A versioned, deterministic RDP cost policy. Coefficients are in RDP
/// clocks; see the module doc for why they are policy, not measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdpCostModel {
    fixed_rdp_clocks: u64,
    per_command: u64,
    /// Command fetch: one 64-bit transfer per RDP clock.
    wire_bytes_per_clock: u64,
    per_triangle: u64,
    per_rectangle: u64,
    per_load_pipe_tile_sync: u64,
    per_full_sync: u64,
    /// TMEM fill: one 64-bit word per RDP clock.
    tmem_bytes_per_clock: u64,
    color_write_bytes_per_clock: u64,
    cpu_clocks_per_rdp_clock_num: u64,
    cpu_clocks_per_rdp_clock_den: u64,
}

impl RdpCostModel {
    /// The first compatibility policy. Frozen: a retune is a new constant.
    pub const COMPATIBILITY_V1: Self = Self {
        fixed_rdp_clocks: 64,
        per_command: 2,
        wire_bytes_per_clock: 8,
        // Raw triangles do not populate `declared_color_write_bytes`, and
        // FullSync frames on N64 span a substantial fraction of one VI field.
        // Sizing triangle + FullSync clocks so full render frames cross the
        // VI edge (capped at one VI field by the scheduler) lets the host RDP
        // worker finish during the inter-pump sleep without blocking audio or
        // losing determinism.
        per_triangle: 10_000,
        per_rectangle: 256,
        per_load_pipe_tile_sync: 4,
        per_full_sync: 32,
        tmem_bytes_per_clock: 8,
        color_write_bytes_per_clock: 4,
        cpu_clocks_per_rdp_clock_num: 3,
        cpu_clocks_per_rdp_clock_den: 2,
    };

    /// V1 with `per_triangle` lowered from 10,000 to 5,000 RDP clocks
    /// (7,500 CPU clocks, ~80 us). Keeps smaller (<200-triangle) batches inside
    /// a single VI field while letting heavy 3D combat batches cross the VI edge
    /// to overlap the inter-pump sleep under contention; paired with concurrent
    /// VI presentation so committed front buffers are never skipped. Still
    /// policy, not silicon timing. Frozen: a retune is a new constant.
    pub const COMPATIBILITY_V2: Self = Self {
        per_triangle: 5_000,
        ..Self::COMPATIBILITY_V1
    };
}

fn count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// The policy's emulated duration for one batch, unclamped. Callers impose
/// their own ordering floor (after SP completion) and presentation cap.
pub fn estimate_rdp_retirement_cycles(
    model: &RdpCostModel,
    inputs: &RawDpcWorkloadInputs,
) -> RdpCpuCycles {
    let structural = inputs.structural;
    let syncs = structural.sync_sites();
    let terms = [
        model.fixed_rdp_clocks,
        model
            .per_command
            .saturating_mul(count(structural.command_count())),
        count(structural.wire_bytes()).div_ceil(model.wire_bytes_per_clock),
        model
            .per_triangle
            .saturating_mul(count(structural.triangles().total())),
        model
            .per_rectangle
            .saturating_mul(count(structural.rectangles().total())),
        model
            .per_load_pipe_tile_sync
            .saturating_mul(count(syncs.load() + syncs.pipe() + syncs.tile())),
        model.per_full_sync.saturating_mul(count(syncs.full())),
        inputs.tmem_load_bytes.div_ceil(model.tmem_bytes_per_clock),
        inputs
            .declared_color_write_bytes
            .div_ceil(model.color_write_bytes_per_clock),
    ];
    let rdp_clocks = terms.into_iter().fold(0u64, u64::saturating_add);
    RdpCpuCycles(
        rdp_clocks
            .saturating_mul(model.cpu_clocks_per_rdp_clock_num)
            .div_ceil(model.cpu_clocks_per_rdp_clock_den),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect_raw_rdp_structural_workload;

    /// Opcode 0x0f triangle (shade+texture+depth: 22 words), texture
    /// rectangle (4 words), fill rectangle, load/pipe/tile/full syncs.
    fn fixture_words() -> Vec<u32> {
        let mut words = vec![0x0f00_0000];
        words.extend(std::iter::repeat_n(0, 43));
        words.extend([0x2400_0000, 0, 0, 0]);
        words.extend([0x3600_0000, 0]);
        for opcode in [0x26u32, 0x27, 0x28, 0x29] {
            words.extend([opcode << 24, 0]);
        }
        words
    }

    fn structural(words: &[u32]) -> RawRdpStructuralWorkload {
        inspect_raw_rdp_structural_workload(words)
            .unwrap()
            .complete()
            .unwrap()
    }

    fn fixture() -> RawDpcWorkloadInputs {
        RawDpcWorkloadInputs::new(structural(&fixture_words()), 2048, 4096)
    }

    #[test]
    fn exact_fixture_value() {
        let inputs = fixture();
        let s = inputs.structural();
        assert_eq!(s.command_count(), 7);
        assert_eq!(s.wire_bytes(), 176 + 16 + 8 + 32);
        assert_eq!(s.triangles().total(), 1);
        assert_eq!(s.rectangles().total(), 2);
        // 64 + 2*7 + ceil(232/8)=29 + 10000 + 256*2 + 4*3 + 32 + 2048/8=256 + 4096/4=1024
        let rdp = 64 + 14 + 29 + 10_000 + 512 + 12 + 32 + 256 + 1024;
        assert_eq!(rdp, 11_943);
        assert_eq!(
            estimate_rdp_retirement_cycles(&RdpCostModel::COMPATIBILITY_V1, &inputs),
            RdpCpuCycles::new(17_915),
            "ceil(11943 * 3 / 2)"
        );
    }

    #[test]
    fn v2_differs_from_v1_only_in_triangle_cost() {
        let inputs = fixture();
        // V1's 11,943 RDP clocks less 5,000 for the one triangle.
        assert_eq!(
            estimate_rdp_retirement_cycles(&RdpCostModel::COMPATIBILITY_V2, &inputs),
            RdpCpuCycles::new(10_415),
            "ceil(6943 * 3 / 2)"
        );
        assert_eq!(
            RdpCostModel {
                per_triangle: RdpCostModel::COMPATIBILITY_V1.per_triangle,
                ..RdpCostModel::COMPATIBILITY_V2
            },
            RdpCostModel::COMPATIBILITY_V1
        );
    }

    #[test]
    fn default_policy_is_v3_and_ids_are_distinct() {
        assert_eq!(
            RdpRetirementPolicyId::DEFAULT,
            RdpRetirementPolicyId::WorkV3
        );
        assert_eq!(
            RdpRetirementPolicyId::CompatibilityV2.model(),
            RdpRetirementModel::Structural(&RdpCostModel::COMPATIBILITY_V2)
        );
        assert_eq!(
            RdpRetirementPolicyId::CompatibilityV1.model(),
            RdpRetirementModel::Structural(&RdpCostModel::COMPATIBILITY_V1)
        );
        assert_eq!(
            RdpRetirementPolicyId::WorkV3.model(),
            RdpRetirementModel::Work(&RdpWorkModel::WORK_V3)
        );
        assert_eq!(
            RdpRetirementPolicyId::ALL.map(RdpRetirementPolicyId::as_str),
            [
                "fn64.rdp-retirement.compatibility.v1",
                "fn64.rdp-retirement.compatibility.v2",
                "fn64.rdp-retirement.work.v3",
                "fn64.rdp-retirement.released.v4",
            ]
        );
        for policy in RdpRetirementPolicyId::ALL {
            assert_eq!(
                RdpRetirementPolicyId::from_name(policy.as_str()),
                Some(policy)
            );
        }
        assert_eq!(RdpRetirementPolicyId::from_name("work.v3"), None);
    }

    /// Records made before a policy was bound all ran under V2.
    #[test]
    fn only_v2_leaves_a_record_as_it_was() {
        for policy in RdpRetirementPolicyId::ALL {
            let expected =
                (policy != RdpRetirementPolicyId::CompatibilityV2).then_some(policy.as_str());
            assert_eq!(policy.stamp(), expected);
        }
    }

    /// A 150-triangle batch stays well inside one 60 Hz VI field
    /// (1,562,500 CPU clocks at 93.75 MHz) under V2 while V1 saturates it.
    #[test]
    fn v2_keeps_a_150_triangle_batch_inside_one_vi_field() {
        let mut words = Vec::new();
        for _ in 0..150 {
            words.push(0x0800_0000);
            words.extend(std::iter::repeat_n(0, 7));
        }
        let inputs = RawDpcWorkloadInputs::new(structural(&words), 0, 0);
        let field = 93_750_000u64 / 60;
        let v1 = estimate_rdp_retirement_cycles(&RdpCostModel::COMPATIBILITY_V1, &inputs);
        let v2 = estimate_rdp_retirement_cycles(&RdpCostModel::COMPATIBILITY_V2, &inputs);
        assert!(v1.get() > field, "{v1:?}");
        assert!(v2.get() < field * 8 / 10, "{v2:?}");
    }

    #[test]
    fn empty_batch_costs_only_the_fixed_term() {
        assert_eq!(
            estimate_rdp_retirement_cycles(
                &RdpCostModel::COMPATIBILITY_V1,
                &RawDpcWorkloadInputs::default()
            ),
            RdpCpuCycles::new(96)
        );
    }

    #[test]
    fn strictly_monotone_in_every_input() {
        let model = RdpCostModel::COMPATIBILITY_V1;
        let base = fixture();
        let cost = |inputs: RawDpcWorkloadInputs| estimate_rdp_retirement_cycles(&model, &inputs);
        let base_cost = cost(base);
        let base_words = fixture_words();
        let with = |extra: &[u32]| {
            let mut words = base_words.clone();
            words.extend_from_slice(extra);
            RawDpcWorkloadInputs::new(
                structural(&words),
                base.tmem_load_bytes(),
                base.declared_color_write_bytes(),
            )
        };
        let mut triangle = vec![0x0800_0000];
        triangle.extend(std::iter::repeat_n(0, 7));
        let cases = [
            ("noop command", with(&[0, 0])),
            ("triangle", with(&triangle)),
            ("fill rectangle", with(&[0x3600_0000, 0])),
            ("pipe sync", with(&[0x2700_0000, 0])),
            ("full sync", with(&[0x2900_0000, 0])),
            (
                "tmem bytes",
                RawDpcWorkloadInputs::new(
                    base.structural(),
                    base.tmem_load_bytes() + 8,
                    base.declared_color_write_bytes(),
                ),
            ),
            (
                "color bytes",
                RawDpcWorkloadInputs::new(
                    base.structural(),
                    base.tmem_load_bytes(),
                    base.declared_color_write_bytes() + 4,
                ),
            ),
        ];
        for (name, inputs) in cases {
            assert!(
                cost(inputs) > base_cost,
                "{name}: {:?} !> {base_cost:?}",
                cost(inputs)
            );
        }
    }

    #[test]
    fn merge_equals_scan_of_concatenation() {
        let a = fixture_words();
        let b = vec![0x3600_0000, 0, 0x2900_0000, 0];
        let mut joined = a.clone();
        joined.extend_from_slice(&b);
        assert_eq!(structural(&a).merge(structural(&b)), structural(&joined));
        let merged = RawDpcWorkloadInputs::new(structural(&a), 10, 20)
            .merge(RawDpcWorkloadInputs::new(structural(&b), 1, 2));
        assert_eq!(
            merged,
            RawDpcWorkloadInputs::new(structural(&joined), 11, 22)
        );
    }

    #[test]
    fn ten_runs_are_identical() {
        let first = estimate_rdp_retirement_cycles(&RdpCostModel::COMPATIBILITY_V1, &fixture());
        for _ in 0..10 {
            assert_eq!(
                estimate_rdp_retirement_cycles(&RdpCostModel::COMPATIBILITY_V1, &fixture()),
                first
            );
        }
    }

    #[test]
    fn saturates_instead_of_wrapping() {
        let huge =
            RawDpcWorkloadInputs::new(RawRdpStructuralWorkload::default(), u64::MAX, u64::MAX);
        assert_eq!(
            estimate_rdp_retirement_cycles(&RdpCostModel::COMPATIBILITY_V1, &huge),
            RdpCpuCycles::new(u64::MAX.div_ceil(2))
        );
    }
}
