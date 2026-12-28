//! Bounded, content-free aggregate summary of blocking unsupported destinations
//! emitted inside the recompile report (`fn64.rom-recompile-report.v1`).
//!
//! Counts are keyed strictly by closed enum labels (`DestinationReason`,
//! `ConcreteTransferKind`, `UnmappedHardwareDomain`): zero ROM titles, paths,
//! hashes, bank names, or guest addresses enter the serialized summary.

use fn64_discover::closure::{
    ConcreteTransferKind, UnmappedHardwareDomain, UnsupportedDestinationAuditV1,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Bounded aggregate breakdown of blocking unsupported destinations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct UnsupportedDestinationReasonsSummaryV1 {
    /// Blocking unsupported destinations counted by `DestinationReason::label`.
    /// Sums to `unsupported_destinations`.
    pub(super) by_reason: BTreeMap<String, u64>,
    /// Incoming edges into blocking unsupported destinations, counted by edge kind.
    pub(super) by_edge_kind: BTreeMap<String, u64>,
    /// Incoming edges into blocking unsupported destinations, counted by
    /// `<reason>:<edge_kind>`.
    pub(super) by_reason_and_edge_kind: BTreeMap<String, u64>,
    /// Blocking `outside_all_mappings` destinations falling in a named
    /// unmapped hardware domain (omitted when empty).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) by_hardware_domain: BTreeMap<String, u64>,
}

impl UnsupportedDestinationReasonsSummaryV1 {
    pub(super) fn is_empty(&self) -> bool {
        self.by_reason.is_empty()
            && self.by_edge_kind.is_empty()
            && self.by_reason_and_edge_kind.is_empty()
            && self.by_hardware_domain.is_empty()
    }
}

pub(super) fn summarize_blocking_unsupported(
    audit: &[UnsupportedDestinationAuditV1],
    guarded_exit_targets: &BTreeSet<u32>,
) -> UnsupportedDestinationReasonsSummaryV1 {
    let mut summary = UnsupportedDestinationReasonsSummaryV1::default();
    for entry in audit {
        // Static unbacked-target stubs and guarded fail-closed unmapped exits
        // are tracked separately in `impossible_target_stubs` /
        // `absent_device_target_stubs` / `guarded_unmapped_exits`.
        if entry.trap_stub_region().is_some()
            || guarded_exit_targets.contains(&entry.destination_va)
        {
            continue;
        }
        let reason = entry.reason.label();
        *summary.by_reason.entry(reason.to_owned()).or_insert(0) += 1;
        if let Some(domain) = entry.reason.unmapped_hardware_domain(entry.destination_va) {
            *summary
                .by_hardware_domain
                .entry(hardware_domain_label(domain).to_owned())
                .or_insert(0) += 1;
        }
        for edge in &entry.incoming {
            let kind = transfer_kind_label(edge.kind);
            *summary.by_edge_kind.entry(kind.to_owned()).or_insert(0) += 1;
            *summary
                .by_reason_and_edge_kind
                .entry(format!("{reason}:{kind}"))
                .or_insert(0) += 1;
        }
    }
    summary
}

fn hardware_domain_label(domain: UnmappedHardwareDomain) -> &'static str {
    match domain {
        UnmappedHardwareDomain::ExpansionPakRdram => "expansion_pak_rdram",
        UnmappedHardwareDomain::RspDmem => "rsp_dmem",
        UnmappedHardwareDomain::RspImem => "rsp_imem",
    }
}

fn transfer_kind_label(kind: ConcreteTransferKind) -> &'static str {
    match kind {
        ConcreteTransferKind::Tail => "tail",
        ConcreteTransferKind::Call => "call",
        ConcreteTransferKind::CallContinuation => "call_continuation",
        ConcreteTransferKind::BranchTaken { link: false } => "branch_taken",
        ConcreteTransferKind::BranchTaken { link: true } => "branch_taken_link",
        ConcreteTransferKind::BranchFallthrough { link: false } => "branch_fallthrough",
        ConcreteTransferKind::BranchFallthrough { link: true } => "branch_fallthrough_link",
        ConcreteTransferKind::BranchLikelyTaken { link: false } => "branch_likely_taken",
        ConcreteTransferKind::BranchLikelyTaken { link: true } => "branch_likely_taken_link",
        ConcreteTransferKind::BranchLikelyFallthrough { link: false } => {
            "branch_likely_fallthrough"
        }
        ConcreteTransferKind::BranchLikelyFallthrough { link: true } => {
            "branch_likely_fallthrough_link"
        }
        ConcreteTransferKind::ResolvedIndirectJump => "resolved_indirect_jump",
        ConcreteTransferKind::ResolvedIndirectCall => "resolved_indirect_call",
        ConcreteTransferKind::ResolvedIndirectCallContinuation => {
            "resolved_indirect_call_continuation"
        }
        ConcreteTransferKind::OpenIndirectCallContinuation => "open_indirect_call_continuation",
        ConcreteTransferKind::PlainFallthrough => "plain_fallthrough",
        ConcreteTransferKind::DelayEntryContinuation => "delay_entry_continuation",
        ConcreteTransferKind::RanOffEndFallthrough => "ran_off_end_fallthrough",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_discover::closure::{DestinationReason, IncomingTransferV1};

    fn edge(kind: ConcreteTransferKind, source_site_va: u32) -> IncomingTransferV1 {
        IncomingTransferV1 {
            bank: "boot".to_owned(),
            block_start_va: 0x8000_0400,
            block_end_va: 0x8000_0420,
            source_site_va,
            kind,
        }
    }

    #[test]
    fn summarizes_blocking_reasons_and_edges_while_excluding_static_stubs() {
        let audit = vec![
            // Static unbacked impossible target (0x8080_0000 via Call) -> stubbed, excluded.
            UnsupportedDestinationAuditV1 {
                destination_va: 0x8080_0000,
                reason: DestinationReason::OutsideAllMappings,
                incoming: vec![edge(ConcreteTransferKind::Call, 0x8000_0408)],
            },
            // Blocking Expansion Pak target with two incoming edges.
            UnsupportedDestinationAuditV1 {
                destination_va: 0x8040_1000,
                reason: DestinationReason::OutsideAllMappings,
                incoming: vec![
                    edge(ConcreteTransferKind::Call, 0x8000_0410),
                    edge(ConcreteTransferKind::ResolvedIndirectJump, 0x8000_0418),
                ],
            },
            // Blocking IntoProvenData target.
            UnsupportedDestinationAuditV1 {
                destination_va: 0x8000_2000,
                reason: DestinationReason::IntoProvenData,
                incoming: vec![edge(
                    ConcreteTransferKind::BranchTaken { link: false },
                    0x8000_041c,
                )],
            },
        ];

        let summary = summarize_blocking_unsupported(&audit, &BTreeSet::new());
        assert!(!summary.is_empty());
        assert_eq!(summary.by_reason.get("outside_all_mappings"), Some(&1));
        assert_eq!(summary.by_reason.get("into_proven_data"), Some(&1));
        assert_eq!(summary.by_reason.values().sum::<u64>(), 2);
        assert_eq!(summary.by_edge_kind.get("call"), Some(&1));
        assert_eq!(summary.by_edge_kind.get("resolved_indirect_jump"), Some(&1));
        assert_eq!(summary.by_edge_kind.get("branch_taken"), Some(&1));
        assert_eq!(
            summary
                .by_reason_and_edge_kind
                .get("outside_all_mappings:call"),
            Some(&1)
        );
        assert_eq!(
            summary
                .by_reason_and_edge_kind
                .get("outside_all_mappings:resolved_indirect_jump"),
            Some(&1)
        );
        assert_eq!(
            summary
                .by_reason_and_edge_kind
                .get("into_proven_data:branch_taken"),
            Some(&1)
        );
        assert_eq!(
            summary.by_hardware_domain.get("expansion_pak_rdram"),
            Some(&1)
        );

        let serialized = serde_json::to_string(&summary).unwrap();
        assert!(!serialized.contains("8040"));
        assert!(!serialized.contains("boot"));
    }

    #[test]
    fn empty_when_no_blocking_unsupported_destinations() {
        let audit = vec![UnsupportedDestinationAuditV1 {
            destination_va: 0x8080_0000,
            reason: DestinationReason::OutsideAllMappings,
            incoming: vec![edge(ConcreteTransferKind::Tail, 0x8000_0408)],
        }];
        let summary = summarize_blocking_unsupported(&audit, &BTreeSet::new());
        assert!(summary.is_empty());

        let guarded_audit = vec![UnsupportedDestinationAuditV1 {
            destination_va: 0x8040_2000,
            reason: DestinationReason::OutsideAllMappings,
            incoming: vec![edge(ConcreteTransferKind::Call, 0x8000_0408)],
        }];
        let guarded_summary =
            summarize_blocking_unsupported(&guarded_audit, &BTreeSet::from([0x8040_2000]));
        assert!(guarded_summary.is_empty());
    }
}
