use super::*;
use fn64_runtime::{
    ContInput, ControllerPollOrdinal, ControllerPort, ControllerPortSet, InputBundle,
    InputRecording, NetplaySessionId, RdramPtr, ReplayInputSource,
};

fn run_on_fresh_session<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::spawn(|| {
        let out = body();
        let _ = crate::teardown_and_reset_session();
        out
    })
    .join()
    .expect("memory_rules test thread")
}

fn register_reference_backend(rdram_len: usize) {
    use fn64_render::RenderBackend as _;
    let mut backend = fn64_render_reference::ReferenceBackend::new();
    backend
        .create(&fn64_render::RenderConfig::ntsc(320, 240))
        .expect("create ReferenceBackend");
    crate::set_render_backend(Box::new(backend), rdram_len);
}

fn rule(
    id: &str,
    seq: u64,
    raw_addr: u32,
    width: MemoryRuleWidth,
    predicate: MemoryRulePredicate,
    action: MemoryRuleAction,
) -> MemoryRule {
    MemoryRule {
        rule_id: id.to_owned(),
        label: format!("rule {id}"),
        enabled: true,
        sequence_number: seq,
        event: MemoryRuleEvent::OnViBoundary,
        address: RdramRuleAddress::parse(raw_addr, width).expect("valid synthetic address"),
        width,
        predicate,
        action,
    }
}

#[test]
fn gameshark_parses_80_81_a0_a1_and_chained_d0_d1_d2_d3() {
    let source = r#"
        # Synthetic clean-room GameShark codes
        [Synthetic Group A]
        80100000 002A   // 8-bit KSEG0 freeze
        81100002 1234   ; 16-bit KSEG0 freeze
        A0100004 007F   -- 8-bit KSEG1 alias
        A1100006 ABCD   # 16-bit KSEG1 alias

        [Guarded Codes]
        D0200000 0001
        80200010 00FE

        D1200002 0055
        D2200004 0000
        D3200006 0000
        81200012 CAFE

        # Immediately following line must be unconditional again
        80200014 0011
    "#;

    let group = parse_gameshark_rules("gs-test", "Synthetic GS", source)
        .expect("valid GameShark rules must parse");
    assert_eq!(group.version(), MEMORY_RULE_IR_VERSION);
    assert_eq!(group.rules().len(), 7);

    // 80 / 81 / A0 / A1 map to bounded physical RDRAM
    assert_eq!(group.rules()[0].address.physical(), 0x0010_0000);
    assert_eq!(group.rules()[0].width, MemoryRuleWidth::U8);
    assert_eq!(group.rules()[0].action, MemoryRuleAction::Freeze { value: 0x002A });
    assert_eq!(group.rules()[0].predicate, MemoryRulePredicate::Always);
    assert_eq!(group.rules()[0].label, "Synthetic Group A");

    assert_eq!(group.rules()[1].address.physical(), 0x0010_0002);
    assert_eq!(group.rules()[1].width, MemoryRuleWidth::U16);
    assert_eq!(group.rules()[1].action, MemoryRuleAction::Freeze { value: 0x1234 });

    assert_eq!(group.rules()[2].address.physical(), 0x0010_0004);
    assert_eq!(group.rules()[2].width, MemoryRuleWidth::U8);
    assert_eq!(group.rules()[2].action, MemoryRuleAction::Freeze { value: 0x007F });

    assert_eq!(group.rules()[3].address.physical(), 0x0010_0006);
    assert_eq!(group.rules()[3].width, MemoryRuleWidth::U16);
    assert_eq!(group.rules()[3].action, MemoryRuleAction::Freeze { value: 0xABCD });

    // Single D0 activator
    assert_eq!(group.rules()[4].label, "Guarded Codes");
    assert_eq!(
        group.rules()[4].predicate,
        MemoryRulePredicate::eq(0x8020_0000, MemoryRuleWidth::U8, 0x0001).unwrap()
    );
    assert_eq!(group.rules()[4].address.physical(), 0x0020_0010);

    // Chained D1 + D2 + D3 activators -> All([...])
    assert_eq!(
        group.rules()[5].predicate,
        MemoryRulePredicate::All(vec![
            MemoryRulePredicate::eq(0x8020_0002, MemoryRuleWidth::U16, 0x0055).unwrap(),
            MemoryRulePredicate::ne(0x8020_0004, MemoryRuleWidth::U8, 0x0000).unwrap(),
            MemoryRulePredicate::ne(0x8020_0006, MemoryRuleWidth::U16, 0x0000).unwrap(),
        ])
    );
    assert_eq!(group.rules()[5].address.physical(), 0x0020_0012);
    assert_eq!(group.rules()[5].action, MemoryRuleAction::Freeze { value: 0xCAFE });

    // Subsequent line is unconditional
    assert_eq!(group.rules()[6].predicate, MemoryRulePredicate::Always);
    assert_eq!(group.rules()[6].address.physical(), 0x0020_0014);
}

#[test]
fn gameshark_repeaters_match_explicit_guarded_writes() {
    let conditions = "D0100000 0001\nD1100002 0002\nD2100004 0003\nD3100006 0004";
    for (op, initial, values) in [
        ("80", "00FE", ["00FE", "0000", "0002"]),
        ("A0", "00FE", ["00FE", "0000", "0002"]),
        ("81", "FFFE", ["FFFE", "0100", "0202"]),
        ("A1", "FFFE", ["FFFE", "0100", "0202"]),
    ] {
        let serial = format!("{conditions}\n50000302 0102\n{op}100010 {initial}\n80100020 0005");
        let mut explicit = String::new();
        for (i, value) in values.iter().enumerate() {
            explicit.push_str(&format!("{conditions}\n{op}10001{} {value}\n", 2 * i));
        }
        explicit.push_str("80100020 0005");
        let parse = |s: &str| parse_gameshark_rules("serial", "Serial", s).unwrap();
        let group = parse(&serial);
        assert_eq!(group.rules().len(), 4);
        assert_eq!(
            group.active_simulation_rules_digest(),
            parse(&explicit).active_simulation_rules_digest()
        );
        for (i, rule) in group.rules().iter().enumerate() {
            assert_eq!(rule.sequence_number, i as u64 + 1);
            assert_eq!(rule.rule_id, format!("gs-{:04}", i + 1));
        }
    }
}

#[test]
fn gameshark_repeaters_fail_closed_at_boundaries() {
    let parse = |s: &str| parse_gameshark_rules("serial", "Serial", s);
    for invalid in [
        "50000002 0001\n80100000 0001",
        "50010202 0001\n80100000 0001",
        "50000202 0001",
        "50000202 0001\n[new]\n80100000 0001",
        "50000202 0001\n50000202 0001\n80100000 0001",
        "50000202 0001\n88100000 0001",
        "50000202 0001\nD0100000 0001\n80100000 0001",
        "50000201 0001\n807FFFFF 0000",
        "50000202 0001\nA17FFFFE 0000",
        "50000201 0001\n81100000 0000",
        "50000201 0001\nA0100000 0100",
        "88100000 0100",
        "89100001 0001",
    ] {
        assert!(parse(invalid).is_err(), "{invalid}");
    }
    let large_label = "x".repeat(20_000);
    assert!(parse(&format!("[{large_label}]\n5000FF01 0001\n80100000 0001")).is_err());
    let at_limit = "5000FF00 0001\n807FFFFF 0000\n".repeat(16) + "50001002 0000\n81100000 0001\n";
    assert_eq!(parse(&at_limit).unwrap().rules().len(), MAX_RULES_PER_GROUP);
    assert!(matches!(
        parse(&(at_limit + "80100000 0000")),
        Err(MemoryRuleError::TooManyRules { count: 4097 })
    ));
    assert!(matches!(
        parse(&"5000FF01 0001\n80100000 0000\n".repeat(17)),
        Err(MemoryRuleError::TooManyRules { .. })
    ));
}

#[test]
fn gameshark_button_writes_only_on_held_offline_boundaries() {
    run_on_fresh_session(|| {
        let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        register_reference_backend(rdram.len());
        let storage = unsafe { RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
        let source = "88100000 00AB\nD0100000 00AB\n89100002 1234";
        let group = parse_gameshark_rules("gs", "Button", source).unwrap();
        let unconditional = parse_gameshark_rules(
            "gs",
            "Button",
            "80100000 00AB\nD0100000 00AB\n81100002 1234",
        )
        .unwrap();
        assert_ne!(
            group.active_simulation_rules_digest(),
            unconditional.active_simulation_rules_digest()
        );
        let digest = install_rule_group(group.clone()).unwrap();
        assert_eq!(
            set_netplay_session_active(true),
            Err(MemoryRuleError::DisallowedInNetplay)
        );
        crate::vi::arm_vi_retrace(10);
        let read = || unsafe {
            (
                storage.read_u8(RdramAddr::from_offset(0x100000)),
                storage.read_u16(RdramAddr::from_offset(0x100002)),
            )
        };
        for (at, held) in [(10, false), (20, true), (30, true), (40, false)] {
            unsafe {
                storage.write_u8(RdramAddr::from_offset(0x100000), 0);
                storage.write_u16(RdramAddr::from_offset(0x100002), 0);
            }
            if at != 10 {
                set_gameshark_button_pressed(held).unwrap();
            }
            assert_eq!(crate::advance_virtual_time(at - 1).vi_retrace_ticks(), 0);
            assert_eq!(read(), (0, 0));
            assert_eq!(crate::advance_virtual_time(at).vi_retrace_ticks(), 1);
            assert_eq!(read(), if held { (0xab, 0x1234) } else { (0, 0) });
            assert_eq!(
                last_execution_report().unwrap().applied.len(),
                if held { 2 } else { 0 }
            );
            assert_eq!(active_simulation_rules_digest(), digest);
        }
        clear_rule_group();
        set_netplay_session_active(true).unwrap();
        assert_eq!(
            set_gameshark_button_pressed(true),
            Err(MemoryRuleError::DisallowedInNetplay)
        );
        assert_eq!(
            install_rule_group(group),
            Err(MemoryRuleError::DisallowedInNetplay)
        );
    });
}

#[test]
fn gameshark_rejects_unsupported_opcodes_misalignment_oob_and_malformed_lines() {
    // Unsupported opcodes (patch codes, raw MMIO/ROM prefixes)
    for (line, opcode) in [
        ("EE000000 0000", 0xEE),
        ("F0000000 0000", 0xF0),
        ("F1000000 0000", 0xF1),
        ("A4000000 0001", 0xA4),
        ("B0000000 0001", 0xB0),
    ] {
        let err = parse_gameshark_rules("bad-op", "Bad", line).unwrap_err();
        if matches!(opcode, 0xEE | 0xF0 | 0xF1) {
            assert!(err.to_string().contains(".bps or .ips"));
        }
        assert!(
            matches!(err, MemoryRuleError::UnsupportedOpcode { opcode: got, .. } if got == opcode),
            "expected UnsupportedOpcode(0x{opcode:02X}) for `{line}`, got {err:?}"
        );
    }

    // Odd addresses for 16-bit codes: 81, A1, D1, D3
    for line in [
        "81100001 1234",
        "A1100003 1234",
        "D1100005 1234\n80100010 0001",
        "D3100007 1234\n80100010 0001",
    ] {
        let err = parse_gameshark_rules("odd", "Odd", line).unwrap_err();
        assert!(
            matches!(err, MemoryRuleError::MisalignedAddress { width: MemoryRuleWidth::U16, .. }),
            "expected MisalignedAddress for `{line}`, got {err:?}"
        );
    }

    // 8-bit value > 0x00FF
    for line in [
        "80100000 0100",
        "A0100000 FFFF",
        "D0100000 0200\n80100010 0001",
        "D2100000 1000\n80100010 0001",
    ] {
        let err = parse_gameshark_rules("wide-val", "Wide", line).unwrap_err();
        assert!(
            matches!(err, MemoryRuleError::ValueOutOfRangeForWidth { width: MemoryRuleWidth::U8, .. }),
            "expected ValueOutOfRangeForWidth for `{line}`, got {err:?}"
        );
    }

    // Out-of-RDRAM addresses (>= 8 MiB)
    for line in [
        "80800000 0001",
        "A0800000 0001",
        "817FFFFF 0001", // odd AND would cross 8 MiB
        "81800000 0001",
        "D0800000 0001\n80100010 0001",
    ] {
        let err = parse_gameshark_rules("oob", "OOB", line).unwrap_err();
        assert!(
            matches!(
                err,
                MemoryRuleError::AddressOutOfRdramRange { .. }
                    | MemoryRuleError::MisalignedAddress { .. }
            ),
            "expected OOB/Misaligned for `{line}`, got {err:?}"
        );
    }

    // Malformed lines
    for line in [
        "80100000",
        "80100000 0001 0002",
        "8010000 0001",
        "801000000 0001",
        "80100000 001",
        "80100000 00001",
        "ZZZZZZZZ 0001",
        "80100000 GGGG",
    ] {
        let err = parse_gameshark_rules("malformed", "Bad", line).unwrap_err();
        assert!(
            matches!(err, MemoryRuleError::MalformedCodeLine { .. }),
            "expected MalformedCodeLine for `{line}`, got {err:?}"
        );
    }

    // Dangling activator at EOF or before section header
    assert!(matches!(
        parse_gameshark_rules("dangling", "Dangling", "D0100000 0001"),
        Err(MemoryRuleError::DanglingActivator { line: 1 })
    ));
    assert!(matches!(
        parse_gameshark_rules(
            "dangling-sec",
            "Dangling",
            "D0100000 0001\n[Next]\n80100010 0001"
        ),
        Err(MemoryRuleError::DanglingActivator { line: 1 })
    ));

    // A valid line followed by an invalid line rejects the ENTIRE group
    let mixed = "80100000 0001\nF0100004 0002";
    assert!(matches!(
        parse_gameshark_rules("mixed", "Mixed", mixed),
        Err(MemoryRuleError::UnsupportedOpcode { line: 2, opcode: 0xF0, .. })
    ));
}

#[test]
fn rdram_rule_address_rejects_mmio_rom_and_out_of_range() {
    // Valid physical, KSEG0, and KSEG1 RDRAM
    assert_eq!(
        RdramRuleAddress::parse(0x0010_0000, MemoryRuleWidth::U8)
            .unwrap()
            .physical(),
        0x0010_0000
    );
    assert_eq!(
        RdramRuleAddress::parse(0x8010_0000, MemoryRuleWidth::U16)
            .unwrap()
            .physical(),
        0x0010_0000
    );
    assert_eq!(
        RdramRuleAddress::parse(0xA010_0000, MemoryRuleWidth::U16)
            .unwrap()
            .physical(),
        0x0010_0000
    );

    // MMIO registers (RDRAM regs, SP, DP, MI, VI, AI, PI, RI, SI)
    for mmio in [
        0x03F0_0000,
        0x0400_0000,
        0x0410_0000,
        0x0430_0000,
        0x0440_0000,
        0x0450_0000,
        0x0460_0000,
        0x0470_0000,
        0x0480_0000,
        0x8400_0000,
        0xA400_0000,
        0xA440_0000,
        0xA460_0000,
        0xA480_0000,
    ] {
        assert_eq!(
            RdramRuleAddress::parse(mmio, MemoryRuleWidth::U8),
            Err(MemoryRuleError::MmioAddressNotAllowed { raw_address: mmio }),
            "MMIO address {mmio:#010x} must be rejected"
        );
    }

    // Cartridge ROM / PI domains / PIF
    for non_rdram in [0x0500_0000, 0x1000_0000, 0x1FC0_0000, 0x9000_0000, 0xB000_0000, 0xBFC0_0000]
    {
        assert_eq!(
            RdramRuleAddress::parse(non_rdram, MemoryRuleWidth::U8),
            Err(MemoryRuleError::NonRdramAddress {
                raw_address: non_rdram
            }),
            "non-RDRAM address {non_rdram:#010x} must be rejected"
        );
    }

    // Out-of-RDRAM & KSEG2/3 & unmapped KUSEG
    for oob in [0x0080_0000, 0x8080_0000, 0xA080_0000, 0x2000_0000, 0xC000_0000] {
        assert!(
            matches!(
                RdramRuleAddress::parse(oob, MemoryRuleWidth::U8),
                Err(MemoryRuleError::AddressOutOfRdramRange { .. })
            ),
            "out-of-range address {oob:#010x} must be rejected"
        );
    }
}

#[test]
fn canonical_manifest_digest_is_none_when_inactive_and_distinct_when_changed() {
    let empty = MemoryRuleGroup::new("g0", "Empty", vec![]).unwrap();
    assert_eq!(empty.active_simulation_rules_digest(), None);

    let watch_only = MemoryRuleGroup::new(
        "g-watch",
        "Watch",
        vec![rule(
            "w1",
            1,
            0x8010_0000,
            MemoryRuleWidth::U8,
            MemoryRulePredicate::Always,
            MemoryRuleAction::Watch,
        )],
    )
    .unwrap();
    assert_eq!(watch_only.active_simulation_rules_digest(), None);

    let mut disabled = MemoryRuleGroup::new(
        "g-dis",
        "Disabled",
        vec![rule(
            "r1",
            1,
            0x8010_0000,
            MemoryRuleWidth::U8,
            MemoryRulePredicate::Always,
            MemoryRuleAction::Freeze { value: 0x05 },
        )],
    )
    .unwrap();
    let d1 = disabled
        .active_simulation_rules_digest()
        .expect("active simulation rule produces digest");
    disabled.set_all_enabled(false);
    assert_eq!(disabled.active_simulation_rules_digest(), None);
    disabled.set_all_enabled(true);
    assert_eq!(disabled.active_simulation_rules_digest(), Some(d1));

    // Insertion order does not change digest because rules sort by sequence_number
    let a = MemoryRuleGroup::new(
        "g-order-a",
        "A",
        vec![
            rule(
                "r2",
                20,
                0x8010_0002,
                MemoryRuleWidth::U16,
                MemoryRulePredicate::Always,
                MemoryRuleAction::WriteOnce { value: 0x1234 },
            ),
            rule(
                "r1",
                10,
                0x8010_0000,
                MemoryRuleWidth::U8,
                MemoryRulePredicate::Always,
                MemoryRuleAction::Freeze { value: 0x42 },
            ),
        ],
    )
    .unwrap();
    let b = MemoryRuleGroup::new(
        "g-order-b",
        "B",
        vec![
            rule(
                "r1",
                10,
                0x8010_0000,
                MemoryRuleWidth::U8,
                MemoryRulePredicate::Always,
                MemoryRuleAction::Freeze { value: 0x42 },
            ),
            rule(
                "r2",
                20,
                0x8010_0002,
                MemoryRuleWidth::U16,
                MemoryRulePredicate::Always,
                MemoryRuleAction::WriteOnce { value: 0x1234 },
            ),
        ],
    )
    .unwrap();
    assert_eq!(
        a.active_simulation_rules_digest(),
        b.active_simulation_rules_digest()
    );

    // Changing sequence order or value produces a distinct digest
    let swapped_seq = MemoryRuleGroup::new(
        "g-swapped",
        "Swapped",
        vec![
            rule(
                "r1",
                20,
                0x8010_0000,
                MemoryRuleWidth::U8,
                MemoryRulePredicate::Always,
                MemoryRuleAction::Freeze { value: 0x42 },
            ),
            rule(
                "r2",
                10,
                0x8010_0002,
                MemoryRuleWidth::U16,
                MemoryRulePredicate::Always,
                MemoryRuleAction::WriteOnce { value: 0x1234 },
            ),
        ],
    )
    .unwrap();
    assert_ne!(
        a.active_simulation_rules_digest(),
        swapped_seq.active_simulation_rules_digest()
    );

    let different_val = MemoryRuleGroup::new(
        "g-val",
        "Val",
        vec![rule(
            "r1",
            1,
            0x8010_0000,
            MemoryRuleWidth::U8,
            MemoryRulePredicate::Always,
            MemoryRuleAction::Freeze { value: 0x06 },
        )],
    )
    .unwrap();
    assert_ne!(Some(d1), different_val.active_simulation_rules_digest());
}

#[test]
fn vi_boundary_executes_in_sequence_order_with_write_once_freeze_watch_and_predicates() {
    run_on_fresh_session(|| {
        let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        register_reference_backend(rdram.len());
        let storage = unsafe { RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };

        // Out-of-order insertion: seq 30 depends on seq 10, seq 20 is WriteOnce,
        // seq 40 is Watch observing seq 30's big-endian U16 write.
        let group = MemoryRuleGroup::new(
            "exec-order",
            "Execution Order",
            vec![
                rule(
                    "watch-u16",
                    40,
                    0x8010_0012,
                    MemoryRuleWidth::U16,
                    MemoryRulePredicate::Always,
                    MemoryRuleAction::Watch,
                ),
                rule(
                    "cond-freeze-u16",
                    30,
                    0x8010_0012,
                    MemoryRuleWidth::U16,
                    MemoryRulePredicate::eq(0x8010_0010, MemoryRuleWidth::U8, 0x5A).unwrap(),
                    MemoryRuleAction::Freeze { value: 0xBEEF },
                ),
                rule(
                    "once-u8",
                    20,
                    0x8010_0014,
                    MemoryRuleWidth::U8,
                    MemoryRulePredicate::ne(0x8010_0016, MemoryRuleWidth::U8, 0x00).unwrap(),
                    MemoryRuleAction::WriteOnce { value: 0x77 },
                ),
                rule(
                    "seed-u8",
                    10,
                    0x8010_0010,
                    MemoryRuleWidth::U8,
                    MemoryRulePredicate::Always,
                    MemoryRuleAction::Freeze { value: 0x5A },
                ),
            ],
        )
        .unwrap();

        install_rule_group(group).expect("install rules");
        crate::vi::arm_vi_retrace(10);

        // Before first VI boundary: zero writes occur!
        assert_eq!(crate::advance_virtual_time(9).vi_retrace_ticks(), 0);
        assert_eq!(unsafe { storage.read_u8(RdramAddr::from_offset(0x0010_0010)) }, 0);
        assert_eq!(unsafe { storage.read_u16(RdramAddr::from_offset(0x0010_0012)) }, 0);

        // VI boundary #1 at t=10:
        // - seq 10 writes 0x5A to 0x10_0010
        // - seq 20 predicate Ne(0x10_0016, 0) is FALSE (currently 0), so WriteOnce does NOT fire yet
        // - seq 30 predicate Eq(0x10_0010, 0x5A) is TRUE (proving seq 10 ran first!), writes 0xBEEF big-endian
        // - seq 40 Watch reads 0xBEEF
        assert_eq!(crate::advance_virtual_time(10).vi_retrace_ticks(), 1);
        assert_eq!(unsafe { storage.read_u8(RdramAddr::from_offset(0x0010_0010)) }, 0x5A);
        assert_eq!(unsafe { storage.read_u8(RdramAddr::from_offset(0x0010_0012)) }, 0xBE);
        assert_eq!(unsafe { storage.read_u8(RdramAddr::from_offset(0x0010_0013)) }, 0xEF);
        assert_eq!(unsafe { storage.read_u16(RdramAddr::from_offset(0x0010_0012)) }, 0xBEEF);
        assert_eq!(unsafe { storage.read_u8(RdramAddr::from_offset(0x0010_0014)) }, 0x00);
        assert!(fired_write_once_sequence_numbers().is_empty());

        let report1 = last_execution_report().expect("report recorded");
        let ids1: Vec<&str> = report1.applied.iter().map(|r| r.rule_id.as_str()).collect();
        assert_eq!(ids1, vec!["seed-u8", "cond-freeze-u16", "watch-u16"]);
        let watches = watch_observations();
        assert_eq!(watches.len(), 1);
        assert_eq!(watches[0].value, 0xBEEF);

        // Now guest sets trigger at 0x10_0016 = 0x01 and overwrites 0x10_0012 = 0x0001
        unsafe {
            storage.write_u8(RdramAddr::from_offset(0x0010_0016), 0x01);
            storage.write_u16(RdramAddr::from_offset(0x0010_0012), 0x0001);
        }

        // VI boundary #2 at t=20: WriteOnce fires now AND Freeze re-applies 0xBEEF!
        assert_eq!(crate::advance_virtual_time(20).vi_retrace_ticks(), 1);
        assert_eq!(unsafe { storage.read_u8(RdramAddr::from_offset(0x0010_0014)) }, 0x77);
        assert_eq!(unsafe { storage.read_u16(RdramAddr::from_offset(0x0010_0012)) }, 0xBEEF);
        assert_eq!(fired_write_once_sequence_numbers(), vec![20]);

        // Guest overwrites both 0x10_0014 (WriteOnce) and 0x10_0012 (Freeze)
        unsafe {
            storage.write_u8(RdramAddr::from_offset(0x0010_0014), 0x99);
            storage.write_u16(RdramAddr::from_offset(0x0010_0012), 0x1111);
        }

        // VI boundary #3 at t=30: WriteOnce stays at guest's 0x99; Freeze restores 0xBEEF!
        assert_eq!(crate::advance_virtual_time(30).vi_retrace_ticks(), 1);
        assert_eq!(unsafe { storage.read_u8(RdramAddr::from_offset(0x0010_0014)) }, 0x99);
        assert_eq!(unsafe { storage.read_u16(RdramAddr::from_offset(0x0010_0012)) }, 0xBEEF);
    });
}

#[test]
fn clean_disable_matches_rule_free_run_and_replay_is_deterministic() {
    fn run_session(mode: &'static str) -> (fn64_runtime::SimulationStateDigest, u16) {
        run_on_fresh_session(move || {
            let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
            unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
            register_reference_backend(rdram.len());
            let storage = unsafe { RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };

            let session = NetplaySessionId::from_bytes(*b"MEMRULEDETERMIN1");
            let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
            let mut rec = InputRecording::new(session, ports, ControllerPollOrdinal::ZERO).unwrap();
            let bundle = InputBundle::try_new(
                session,
                ControllerPollOrdinal::ZERO,
                [(ControllerPort::PORT_1, ContInput::default())],
            )
            .unwrap();
            rec.append(bundle).unwrap();
            let _gate = crate::AuthoritativeControllerInput::install(
                Box::new(ReplayInputSource::new(rec)),
                session,
                ports,
                ControllerPollOrdinal::ZERO,
            )
            .unwrap();

            let gs = "81100020 4321\n80100022 00AB";
            match mode {
                "none" => {}
                "disabled" => {
                    let group = parse_gameshark_rules("g", "G", gs).unwrap();
                    install_rule_group(group).unwrap();
                    assert_eq!(set_rules_enabled(false).unwrap(), None);
                }
                "active" => {
                    let group = parse_gameshark_rules("g", "G", gs).unwrap();
                    assert!(install_rule_group(group).unwrap().is_some());
                }
                _ => unreachable!(),
            }

            crate::vi::arm_vi_retrace(10);
            assert_eq!(crate::advance_virtual_time(30).vi_retrace_ticks(), 3);
            let digest = crate::simulation_state_digest().expect("committed digest");
            let val = unsafe { storage.read_u16(RdramAddr::from_offset(0x0010_0020)) };
            (digest, val)
        })
    }

    let (digest_none, val_none) = run_session("none");
    let (digest_disabled, val_disabled) = run_session("disabled");
    let (digest_active_1, val_active_1) = run_session("active");
    let (digest_active_2, val_active_2) = run_session("active");

    assert_eq!(val_none, 0);
    assert_eq!(val_disabled, 0);
    assert_eq!(
        digest_none, digest_disabled,
        "disabled memory rules must be bit-identical to a rule-free run"
    );

    assert_eq!(val_active_1, 0x4321);
    assert_eq!(val_active_2, 0x4321);
    assert_eq!(
        digest_active_1, digest_active_2,
        "replaying identical active memory rules must be deterministic"
    );
    assert_ne!(
        digest_none, digest_active_1,
        "active memory rules must produce a distinct simulation state digest"
    );
}

#[test]
fn executable_range_and_netplay_are_refused_loudly() {
    run_on_fresh_session(|| {
        let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };

        // Register and load a synthetic executable section at 0x8010_0000..0x8010_1000
        let section_idx = unsafe { crate::register_section(0x1000, 0x8010_0000, 0x1000, &[]) };
        crate::set_section_loaded(section_idx);

        // Mutating rule targeting the executable range fails BEFORE activating any rule
        let bad_group = MemoryRuleGroup::new(
            "exec-target",
            "Bad",
            vec![
                rule(
                    "safe-first",
                    1,
                    0x8020_0000,
                    MemoryRuleWidth::U8,
                    MemoryRulePredicate::Always,
                    MemoryRuleAction::Freeze { value: 0x01 },
                ),
                rule(
                    "hits-code",
                    2,
                    0x8010_0040,
                    MemoryRuleWidth::U16,
                    MemoryRulePredicate::Always,
                    MemoryRuleAction::Freeze { value: 0xFFFF },
                ),
            ],
        )
        .unwrap();
        let err = install_rule_group(bad_group).unwrap_err();
        assert!(
            matches!(
                err,
                MemoryRuleError::ExecutableAddressNotAllowed {
                    ref rule_id,
                    physical_start: 0x0010_0040,
                    physical_end: 0x0010_0042,
                } if rule_id == "hits-code"
            ),
            "unexpected error: {err:?}"
        );
        assert!(
            !has_installed_rules(),
            "failed install must not activate any rule in the group"
        );

        // Read-only Watch on an executable address does not mutate code and is allowed
        let watch_group = MemoryRuleGroup::new(
            "watch-code",
            "Watch",
            vec![rule(
                "watch-only",
                1,
                0x8010_0040,
                MemoryRuleWidth::U16,
                MemoryRulePredicate::Always,
                MemoryRuleAction::Watch,
            )],
        )
        .unwrap();
        assert_eq!(install_rule_group(watch_group).unwrap(), None);
        clear_rule_group();

        // Runtime executable collision check: install a data rule at 0x8030_0000,
        // then dynamically load a section covering 0x8030_0000 -> try_execute fails closed!
        let data_group = MemoryRuleGroup::new(
            "later-overlay",
            "Data",
            vec![rule(
                "data-write",
                1,
                0x8030_0000,
                MemoryRuleWidth::U8,
                MemoryRulePredicate::Always,
                MemoryRuleAction::Freeze { value: 0xAA },
            )],
        )
        .unwrap();
        install_rule_group(data_group).unwrap();
        let late_section = unsafe { crate::register_section(0x2000, 0x8030_0000, 0x400, &[]) };
        crate::set_section_loaded(late_section);
        let runtime_err = try_execute_on_vi_boundary(EmulatedInstant::new(10)).unwrap_err();
        assert!(matches!(
            runtime_err,
            MemoryRuleError::ExecutableAddressNotAllowed { .. }
        ));
        let storage = unsafe { RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
        assert_eq!(
            unsafe { storage.read_u8(RdramAddr::from_offset(0x0030_0000)) },
            0,
            "refused write must leave executable bytes untouched"
        );

        // Netplay cannot activate while rules are installed
        assert_eq!(
            set_netplay_session_active(true),
            Err(MemoryRuleError::DisallowedInNetplay)
        );
        clear_rule_group();
        assert_eq!(set_netplay_session_active(true), Ok(()));

        // Rules cannot install while netplay is active
        let net_group = parse_gameshark_rules("net", "Net", "80200000 0001").unwrap();
        assert_eq!(
            install_rule_group(net_group),
            Err(MemoryRuleError::DisallowedInNetplay)
        );
    });
}

#[cfg(feature = "recomp-rs")]
#[test]
fn recompiled_executable_write_ranges_are_refused_for_mutating_rules() {
    run_on_fresh_session(|| {
        let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        crate::recompiled::push_test_executable_write_range(0x0015_0000, 0x0015_1000);

        let gs = parse_gameshark_rules("code-hit", "Code Hit", "81150020 1234").unwrap();
        assert!(matches!(
            install_rule_group(gs),
            Err(MemoryRuleError::ExecutableAddressNotAllowed {
                physical_start: 0x0015_0020,
                physical_end: 0x0015_0022,
                ..
            })
        ));
        assert!(!has_installed_rules());
    });
}

#[test]
fn predicate_read_on_gpu_resident_surface_does_not_suppress_subsequent_write_invalidation() {
    use std::sync::{Arc, Mutex};

    struct GpuCoherenceRecorder {
        inner: fn64_render_reference::ReferenceBackend,
        sync_ranges: Arc<Mutex<Vec<(u32, u32)>>>,
        invalidated_ranges: Arc<Mutex<Vec<(u32, u32)>>>,
        gpu_value: u16,
    }

    impl fn64_render::RenderBackend for GpuCoherenceRecorder {
        fn create(
            &mut self,
            config: &fn64_render::RenderConfig,
        ) -> Result<(), fn64_render::RenderError> {
            self.inner.create(config)
        }
        fn process_task(
            &mut self,
            rdram: &mut [u8],
            rsp: &mut fn64_runtime::RspMemory,
            task: &fn64_render::OsTask,
            task_addr: u32,
        ) -> Result<fn64_render::FrameStatus, fn64_render::RenderError> {
            self.inner.process_task(rdram, rsp, task, task_addr)
        }
        fn present(
            &mut self,
            request: fn64_render::PresentRequest<'_>,
        ) -> Result<(), fn64_render::RenderError> {
            self.inner.present(request)
        }
        fn resize(&mut self, width: u32, height: u32) {
            self.inner.resize(width, height);
        }
        fn observe_non_rdp_write16(
            &mut self,
            write: fn64_render::NonRdpWrite16,
        ) -> fn64_render::NonRdpWrite16Disposition {
            self.inner.observe_non_rdp_write16(write)
        }
        fn supported_ucodes(&self) -> &[fn64_render::UcodeId] {
            self.inner.supported_ucodes()
        }
    }

    impl fn64_render::RawDpcBackend for GpuCoherenceRecorder {
        fn sync_gpu_resident_rdram_range(
            &mut self,
            range: fn64_render::ir::PhysicalRange,
            rdram: &mut [u8],
        ) -> Result<fn64_render::GpuRangeSyncOutcome, fn64_render::RenderError> {
            self.sync_ranges
                .lock()
                .unwrap()
                .push((range.start().get(), range.end()));
            // Materialize the GPU-resident big-endian U16 into RDRAM so the
            // rule's predicate observes the synced GPU bytes.
            let storage = unsafe { RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
            let [hi, lo] = self.gpu_value.to_be_bytes();
            unsafe {
                storage.write_u8(RdramAddr::from_offset(0x0010_0000), hi);
                storage.write_u8(RdramAddr::from_offset(0x0010_0001), lo);
            }
            Ok(fn64_render::GpuRangeSyncOutcome::Synchronized {
                color_targets_synced: 1,
                z_buffers_synced: 0,
            })
        }

        fn invalidate_gpu_resident_rdram_range(
            &mut self,
            range: fn64_render::ir::PhysicalRange,
        ) -> usize {
            self.invalidated_ranges
                .lock()
                .unwrap()
                .push((range.start().get(), range.end()));
            1
        }
    }

    impl fn64_render::SettingsSink for GpuCoherenceRecorder {
        fn apply_runtime_settings(
            &mut self,
            settings: &fn64_render::RenderRuntimeSettings,
        ) -> Result<fn64_render::RenderSettingsApply, fn64_render::RenderError> {
            self.inner.apply_runtime_settings(settings)
        }
    }

    run_on_fresh_session(|| {
        let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };

        let sync_ranges = Arc::new(Mutex::new(Vec::new()));
        let invalidated_ranges = Arc::new(Mutex::new(Vec::new()));
        let mut inner = fn64_render_reference::ReferenceBackend::new();
        use fn64_render::RenderBackend as _;
        inner
            .create(&fn64_render::RenderConfig::ntsc(320, 240))
            .expect("create inner backend");
        crate::set_render_backend(
            Box::new(GpuCoherenceRecorder {
                inner,
                sync_ranges: Arc::clone(&sync_ranges),
                invalidated_ranges: Arc::clone(&invalidated_ranges),
                gpu_value: 0x1234,
            }),
            rdram.len(),
        );

        // Register a GPU-resident surface covering [0x0010_0000, 0x0010_0100).
        let surface = fn64_render::ir::PhysicalRange::try_new(0x0010_0000, 0x0010_0100).unwrap();
        crate::task_dispatch::record_test_gpu_resident_range(surface);
        assert!(crate::task_dispatch::has_gpu_resident_ranges());

        // Rule predicate reads 0x8010_0000 (which syncs and clears the
        // GPU-resident entry) and then writes 0x5678 to 0x8010_0004 in the
        // same surface. Invalidation MUST still fire on the write!
        let group = MemoryRuleGroup::new(
            "gpu-pred-write",
            "GPU Pred Write",
            vec![rule(
                "pred-then-write",
                1,
                0x8010_0004,
                MemoryRuleWidth::U16,
                MemoryRulePredicate::eq(0x8010_0000, MemoryRuleWidth::U16, 0x1234).unwrap(),
                MemoryRuleAction::Freeze { value: 0x5678 },
            )],
        )
        .unwrap();
        install_rule_group(group).unwrap();

        crate::vi::arm_vi_retrace(10);
        assert_eq!(crate::advance_virtual_time(10).vi_retrace_ticks(), 1);

        assert_eq!(
            *sync_ranges.lock().unwrap(),
            vec![(0x0010_0000, 0x0010_0002)],
            "predicate read must sync the overlapping GPU-resident range"
        );
        assert_eq!(
            *invalidated_ranges.lock().unwrap(),
            vec![(0x0010_0004, 0x0010_0006)],
            "write must invalidate GPU cache even after predicate read cleared the residency marker"
        );
        let storage = unsafe { RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
        assert_eq!(
            unsafe { storage.read_u16(RdramAddr::from_offset(0x0010_0004)) },
            0x5678
        );
    });
}

#[test]
fn online_cheats_are_verified_immutable_and_execute_identically_at_retrace() {
    let play = || {
        run_on_fresh_session(|| {
            let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
            unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
            register_reference_backend(rdram.len());
            let source = "[Boost]\n80100000 0007\nD0100000 0007\n81100002 1234\n";
            let group = parse_gameshark_rules("offline", "Local", source).unwrap();
            let digest = group.active_simulation_rules_digest().unwrap();
            install_rule_group(group.clone()).unwrap();
            assert_eq!(
                install_synced_netplay_rule_group(source, digest),
                Err(MemoryRuleError::DisallowedInNetplay)
            );
            clear_rule_group();
            set_netplay_session_active(true).unwrap();
            assert_eq!(
                install_synced_netplay_rule_group(source, digest),
                Err(MemoryRuleError::DisallowedInNetplay)
            );
            assert_eq!(
                install_rule_group(group.clone()),
                Err(MemoryRuleError::DisallowedInNetplay)
            );
            set_netplay_session_active(false).unwrap();
            assert_eq!(
                install_synced_netplay_rule_group(source, [0; 32]),
                Err(MemoryRuleError::SyncedDigestMismatch)
            );
            for code in ["88100000 0001", "D0100000 0007\n89100002 0001"] {
                assert_eq!(
                    install_synced_netplay_rule_group(code, digest),
                    Err(MemoryRuleError::LocalButtonInNetplay)
                );
            }
            assert!(!has_installed_rules());
            install_synced_netplay_rule_group(source, digest).unwrap();
            assert_eq!(
                install_rule_group(group),
                Err(MemoryRuleError::DisallowedInNetplay)
            );
            assert_eq!(
                set_rules_enabled(false),
                Err(MemoryRuleError::DisallowedInNetplay)
            );
            assert_eq!(
                set_rule_enabled("gs-0001", false),
                Err(MemoryRuleError::DisallowedInNetplay)
            );
            assert_eq!(
                set_gameshark_button_pressed(true),
                Err(MemoryRuleError::DisallowedInNetplay)
            );
            crate::vi::arm_vi_retrace(10);
            assert_eq!(crate::advance_virtual_time(10).vi_retrace_ticks(), 1);
            let storage = unsafe { RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
            assert_eq!(
                unsafe { storage.read_u16(RdramAddr::from_offset(0x100002)) },
                0x1234
            );
            let result = (active_simulation_rules_digest(), last_execution_report());
            assert_eq!(result.0, Some(digest));
            set_netplay_session_active(false).unwrap();
            assert!(!has_installed_rules());
            result
        })
    };
    assert_eq!(play(), play());
}
