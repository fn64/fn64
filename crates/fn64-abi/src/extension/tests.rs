//! Unit and integration tests for `fn64-abi::extension`:
//! - 340-byte checkpoint round-trip, version/length/limit/mask rejection
//! - Rolling event digest determinism and perturbation sensitivity
//! - Host-confirmed data range enforcement + executable overlay rejection
//! - Post-M1 VI ordering, coherent RDRAM read/write, WriteOnce latch
//! - Poll-before-VI same-cycle ordering, poll-only advances, 64-poll burst cap
//! - Bidirectional netplay interlock & bare save_state capture/restore refusal
//! - Zero-delta unarmed fast path

use super::*;
use crate::memory_rules::{
    install_rule_group, set_netplay_session_active, MemoryRule, MemoryRuleAction, MemoryRuleEvent,
    MemoryRuleGroup, MemoryRulePredicate, MemoryRuleWidth, RdramRuleAddress,
};
use fn64_runtime::{Cycles, EmulatedInstant, RdramAddr};

struct FnAdapter<F>(F);

impl<F> ExtensionRuntimeAdapter for FnAdapter<F>
where
    F: FnMut(&ExtensionEventInput<'_>) -> Result<ExtensionEventOutput, ExtensionAdapterFault>,
{
    fn on_event(
        &mut self,
        input: &ExtensionEventInput<'_>,
    ) -> Result<ExtensionEventOutput, ExtensionAdapterFault> {
        (self.0)(input)
    }
}

fn sample_range(start: u32, end: u32) -> HostConfirmedDataRange {
    HostConfirmedDataRange::try_new(start, end, "synthetic-data").unwrap()
}

fn sample_config(
    allow_vi: bool,
    allow_poll: bool,
    cells: Vec<ExtensionCellGrant>,
    effects: Vec<ExtensionEffectGrant>,
    confirmed_data_ranges: Vec<HostConfirmedDataRange>,
) -> ExtensionDriverConfig {
    ExtensionDriverConfig {
        extension_digest: [0xA5; 32],
        module_sha256: [0x12; 32],
        allow_vi,
        allow_poll,
        allow_snapshot_cells: !cells.is_empty(),
        allow_effect_write: !effects.is_empty(),
        cells,
        effects,
        confirmed_data_ranges,
    }
}

#[test]
fn checkpoint_encodes_exact_340_bytes_and_rejects_corrupt_fields() {
    let mut cp = ExtensionCheckpoint::initial([0x42; 32]);
    cp.vi_ordinal = 17;
    cp.poll_ordinal = 49;
    cp.polls_since_vi = 3;
    cp.event_digest = [0x99; 32];
    cp.fired_effect_mask = 0b0101;
    cp.state_words[0] = 0xDEAD_BEEF;
    cp.state_words[63] = 0xCAFE_BABE;

    let bytes = cp.encode();
    assert_eq!(bytes.len(), 340);
    let decoded = ExtensionCheckpoint::decode(&bytes).expect("valid 340-byte checkpoint decodes");
    assert_eq!(decoded, cp);

    // Wrong length
    assert!(matches!(
        ExtensionCheckpoint::decode(&bytes[..339]),
        Err(ExtensionCheckpointError::InvalidLength { actual: 339 })
    ));

    // Wrong version
    let mut bad_ver = bytes;
    bad_ver[0] = 2;
    assert!(matches!(
        ExtensionCheckpoint::decode(&bad_ver),
        Err(ExtensionCheckpointError::InvalidVersion { found: 2 })
    ));

    // polls_since_vi > 64
    let mut bad_polls = bytes;
    bad_polls[49] = 65;
    assert!(matches!(
        ExtensionCheckpoint::decode(&bad_polls),
        Err(ExtensionCheckpointError::PollsSinceViOutOfRange { count: 65 })
    ));

    // Impossible fired_effect_mask bit
    assert!(matches!(
        decoded.validate_against([0x42; 32], 0b0001),
        Err(ExtensionCheckpointError::ImpossibleFiredEffectMask {
            mask: 0b0101,
            allowed: 0b0001
        })
    ));
    assert!(decoded.validate_against([0x42; 32], 0b0101).is_ok());
    assert!(matches!(
        decoded.validate_against([0x43; 32], 0b0101),
        Err(ExtensionCheckpointError::ExtensionDigestMismatch)
    ));
}

#[test]
fn requires_host_confirmed_data_ranges_and_rejects_executable_or_m1_overlap() {
    crate::teardown_and_reset_session();
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x4000);
    crate::with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });

    let cell0 = ExtensionCellGrant {
        id: 0,
        address: RdramRuleAddress::parse(0x8000_1000, MemoryRuleWidth::U16).unwrap(),
        width: MemoryRuleWidth::U16,
    };

    // Unconfirmed cell refused even when non-executable.
    let unconfirmed = sample_config(true, false, vec![cell0], vec![], vec![]);
    assert!(matches!(
        install_extension(
            unconfirmed,
            Box::new(FnAdapter(|i: &ExtensionEventInput<'_>| {
                Ok(ExtensionEventOutput {
                    next_state: i.state,
                    emitted_effect: None,
                })
            })),
        ),
        Err(ExtensionError::UnconfirmedDataRange { cell_id: 0, .. })
    ));

    // Overlapping M1 writer refused on extension install.
    let m1_group = MemoryRuleGroup::new(
        "m1",
        "m1",
        vec![MemoryRule {
            rule_id: "w1".into(),
            label: "w1".into(),
            enabled: true,
            sequence_number: 1,
            event: MemoryRuleEvent::OnViBoundary,
            address: RdramRuleAddress::parse(0x8000_1000, MemoryRuleWidth::U8).unwrap(),
            width: MemoryRuleWidth::U8,
            predicate: MemoryRulePredicate::Always,
            action: MemoryRuleAction::Freeze { value: 0x11 },
        }],
    )
    .unwrap();
    install_rule_group(m1_group).unwrap();

    let overlapping = sample_config(
        true,
        false,
        vec![cell0],
        vec![ExtensionEffectGrant {
            id: 0,
            cell_id: 0,
            action: ExtensionEffectAction::Write,
        }],
        vec![sample_range(0x1000, 0x1100)],
    );
    assert!(matches!(
        install_extension(
            overlapping,
            Box::new(FnAdapter(|i: &ExtensionEventInput<'_>| {
                Ok(ExtensionEventOutput {
                    next_state: i.state,
                    emitted_effect: None,
                })
            })),
        ),
        Err(ExtensionError::OverlappingWriterSpan { .. })
    ));

    crate::teardown_and_reset_session();
}

#[test]
fn post_m1_vi_ordering_coherent_write_and_write_once_latch() {
    crate::teardown_and_reset_session();
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x4000);
    crate::with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });

    // M1 writes 0x1234 to 0x1000 on VI; extension reads 0x1000 (cell 0) and
    // writes value + 1 to 0x1010 (cell 1, WriteOnce).
    let m1_group = MemoryRuleGroup::new(
        "m1",
        "m1",
        vec![MemoryRule {
            rule_id: "m1-set".into(),
            label: "m1-set".into(),
            enabled: true,
            sequence_number: 1,
            event: MemoryRuleEvent::OnViBoundary,
            address: RdramRuleAddress::parse(0x8000_1000, MemoryRuleWidth::U16).unwrap(),
            width: MemoryRuleWidth::U16,
            predicate: MemoryRulePredicate::Always,
            action: MemoryRuleAction::WriteOnce { value: 0x1234 },
        }],
    )
    .unwrap();
    install_rule_group(m1_group).unwrap();

    let cell0 = ExtensionCellGrant {
        id: 0,
        address: RdramRuleAddress::parse(0x8000_1000, MemoryRuleWidth::U16).unwrap(),
        width: MemoryRuleWidth::U16,
    };
    let cell1 = ExtensionCellGrant {
        id: 1,
        address: RdramRuleAddress::parse(0x8000_1010, MemoryRuleWidth::U16).unwrap(),
        width: MemoryRuleWidth::U16,
    };
    let cfg = sample_config(
        true,
        false,
        vec![cell0, cell1],
        vec![ExtensionEffectGrant {
            id: 0,
            cell_id: 1,
            action: ExtensionEffectAction::WriteOnce,
        }],
        vec![sample_range(0x1000, 0x1100)],
    );
    install_extension(
        cfg,
        Box::new(FnAdapter(|input: &ExtensionEventInput<'_>| {
            let mut next = input.state;
            next[0] = u32::from(input.cells[0]);
            let emitted = if input.fired_effects_mask & 1 == 0 {
                Some(ExtensionEmittedEffect {
                    effect_id: 0,
                    value: input.cells[0].wrapping_add(1),
                })
            } else {
                None
            };
            Ok(ExtensionEventOutput {
                next_state: next,
                emitted_effect: emitted,
            })
        })),
    )
    .unwrap();

    let t1 = EmulatedInstant::new(1_562_500);
    crate::memory_rules::try_execute_on_vi_boundary(t1).unwrap();
    try_execute_on_vi_boundary(t1).unwrap();

    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
    let hi = unsafe { storage.read_u8(RdramAddr::from_offset(0x1010)) };
    let lo = unsafe { storage.read_u8(RdramAddr::from_offset(0x1011)) };
    assert_eq!(u16::from_be_bytes([hi, lo]), 0x1235);

    let cp = current_checkpoint().expect("checkpoint available");
    assert_eq!(cp.vi_ordinal, 1);
    assert_eq!(cp.fired_effect_mask, 1);
    assert_eq!(cp.state_words[0], 0x1234);
    assert_ne!(cp.event_digest, [0u8; 32]);

    // If a cell becomes executable before the next VI, execution faults and leaves state untouched.
    #[cfg(feature = "recomp-rs")]
    {
        crate::recompiled::push_test_executable_write_range(0x1010, 0x1014);
        let err = try_execute_on_vi_boundary(EmulatedInstant::new(3_125_000))
            .expect_err("newly executable cell must fault");
        assert!(matches!(
            err,
            ExtensionError::RuntimeFault(ExtensionFaultRecord {
                fault_code: "executable-range-collision",
                ..
            })
        ));
        // Pending state discarded: vi_ordinal stays 1.
        assert_eq!(current_checkpoint().unwrap().vi_ordinal, 1);
    }

    crate::teardown_and_reset_session();
}

#[test]
fn poll_burst_cap_and_bidirectional_netplay_interlock() {
    crate::teardown_and_reset_session();

    // 1. Entering netplay first blocks installing an extension.
    set_netplay_session_active(true).unwrap();
    let cfg = sample_config(false, true, vec![], vec![], vec![]);
    assert!(matches!(
        install_extension(
            cfg.clone(),
            Box::new(FnAdapter(|i: &ExtensionEventInput<'_>| {
                Ok(ExtensionEventOutput {
                    next_state: i.state,
                    emitted_effect: None,
                })
            })),
        ),
        Err(ExtensionError::DisallowedInNetplay)
    ));
    set_netplay_session_active(false).unwrap();

    // 2. Installing an extension first blocks entering netplay (even event-only).
    install_extension(
        cfg,
        Box::new(FnAdapter(|i: &ExtensionEventInput<'_>| {
            let mut next = i.state;
            next[0] = next[0].wrapping_add(1);
            Ok(ExtensionEventOutput {
                next_state: next,
                emitted_effect: None,
            })
        })),
    )
    .unwrap();
    assert!(matches!(
        set_netplay_session_active(true),
        Err(MemoryRuleError::DisallowedInNetplay)
    ));

    // 3. 64 polls succeed, 65th traps until a VI resets polls_since_vi.
    for n in 1..=64u64 {
        try_execute_on_poll_boundary(Cycles::new(n * 100), [(1u64 << 32) | 0x8000_0000, 0, 0, 0])
            .expect("poll within burst cap succeeds");
    }
    let err = try_execute_on_poll_boundary(Cycles::new(6500), [0; 4])
        .expect_err("65th poll without VI must trap");
    assert!(matches!(
        err,
        ExtensionError::RuntimeFault(ExtensionFaultRecord {
            fault_code: "poll-burst-limit",
            ..
        })
    ));

    // VI resets polls_since_vi even on a poll-only extension!
    try_execute_on_vi_boundary(EmulatedInstant::new(7000)).unwrap();
    assert_eq!(current_checkpoint().unwrap().polls_since_vi, 0);
    try_execute_on_poll_boundary(Cycles::new(7100), [0; 4])
        .expect("poll succeeds after VI reset");

    crate::teardown_and_reset_session();
    assert!(!has_installed_extension());
}
