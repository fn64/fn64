    use super::*;

    mod os_stop_thread {
        use super::*;

        const BASE: u32 = 0x8000_1000;
        const SYMBOL: HostBindingSymbol = HostBindingSymbol::OsStopThread;

        fn i(opcode: u32, rt: u32, rs: u32, imm: i16) -> u32 {
            opcode << 26 | rs << 21 | rt << 16 | u32::from(imm as u16)
        }

        fn mov(dst: u32, src: u32) -> u32 {
            src << 21 | dst << 11 | 0x25
        }

        fn jal(slot: u32) -> u32 {
            0x0c00_1000 | slot
        }

        fn branch(words: &mut [u32], at: usize, target: usize) {
            words[at] |= (target - at - 1) as u32;
        }

        fn stop_thread(spilled: bool) -> Vec<u32> {
            let thread = if spilled { 13 } else { 19 };
            let mut words = vec![
                i(9, 29, 29, -40),
                i(0x2b, 31, 29, 36),
                if spilled {
                    i(0x2b, 4, 29, 40)
                } else {
                    mov(thread, 4)
                },
                jal(0),
                0,
                if spilled {
                    i(0x2b, 2, 29, 16)
                } else {
                    mov(20, 2)
                },
            ];
            if spilled {
                words.push(i(0x23, thread, 29, 40));
            }
            let null_check = words.len();
            words.extend([i(4, 0, thread, 0), 0, i(0x25, 9, thread, 0x10)]);
            let mut runnable_branch = None;
            if spilled {
                words.push(i(9, 10, 0, 1));
            } else {
                words.push(i(9, 10, 0, 2));
                runnable_branch = Some(words.len());
                words.extend([i(4, 10, 9, 0), i(9, 10, 0, 8)]);
            }
            let state_check = words.len();
            words.extend([i(if spilled { 4 } else { 5 }, 10, 9, 0), 0]);
            let dequeue = words.len();
            words.extend([
                i(0x23, 4, thread, 0x08),
                mov(5, thread),
                i(9, 8, 0, 1),
                jal(1),
                i(0x29, 8, thread, 0x10),
            ]);
            let skip_dispatch = words.len();
            words.extend([i(4, 0, 0, 0), 0]);
            let dispatch = words.len();
            words.extend([
                i(0x0f, 14, 0, 0x8022u16 as i16),
                i(0x23, 14, 14, 0x2000),
                i(9, 8, 0, 1),
                jal(2),
                i(0x29, 8, 14, 0x10),
            ]);
            let restore = words.len();
            words.extend([
                jal(3),
                if spilled {
                    i(0x23, 4, 29, 16)
                } else {
                    mov(4, 20)
                },
                i(0x23, 31, 29, 36),
                0x03e0_0008,
                i(9, 29, 29, 40),
            ]);
            if let Some(at) = runnable_branch {
                branch(&mut words, at, dequeue);
            }
            branch(&mut words, null_check, dispatch);
            branch(&mut words, state_check, restore);
            branch(&mut words, skip_dispatch, restore);
            words
        }

        #[test]
        fn os_stop_thread_matches_register_resident_and_spilled_paths() {
            assert_eq!(WM_BLOCK_RUNTIME_HOST_SYMBOLS.len(), 15);
            assert!(!WM_BLOCK_RUNTIME_HOST_SYMBOLS.contains(&SYMBOL));
            assert_eq!(discover_stop_thread_host_binding(&[], BASE), Ok(None));
            for spilled in [false, true] {
                let words = stop_thread(spilled);
                assert_eq!(
                    discover_stop_thread_host_binding(&words, BASE),
                    Ok(Some(HostBinding {
                        symbol: SYMBOL,
                        vram: BASE
                    }))
                );
                let double = [words.as_slice(), words.as_slice()].concat();
                assert_eq!(
                    discover_stop_thread_host_binding(&double, BASE),
                    Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                        symbol: SYMBOL,
                        candidates: vec![BASE, BASE + words.len() as u32 * 4],
                    })
                );
            }
        }

        #[test]
        fn os_stop_thread_requires_the_state_transitions_and_both_call_paths() {
            let words = stop_thread(false);
            for (expected, replacement) in [
                (i(0x25, 9, 19, 0x10), i(0x25, 9, 19, 0x12)),
                (i(9, 10, 0, 8), i(9, 10, 0, 4)),
                (i(0x23, 4, 19, 0x08), i(0x23, 4, 19, 0x0c)),
                (mov(5, 19), mov(5, 0)),
                (i(0x29, 8, 19, 0x10), 0),
                (i(0x29, 8, 14, 0x10), 0),
                (jal(2), jal(1)),
                (mov(4, 20), mov(4, 0)),
                (i(9, 29, 29, 40), i(9, 29, 29, 32)),
            ] {
                let mut wrong = words.clone();
                let at = wrong.iter().position(|&word| word == expected).unwrap();
                wrong[at] = replacement;
                assert_eq!(
                    discover_stop_thread_host_binding(&wrong, BASE),
                    Ok(None),
                    "word {at}"
                );
            }
        }
    }

    mod os_pi_candidate_classifier {
        use super::*;
        use crate::cfg::{BasicBlock, BlockTerminator};
        use crate::facts::{
            executable_range_subject, function_entry_subject, BankAddr, CandidateDetector, Fact,
            FunctionEntryEvidence, ProofState,
        };

        const BASE: u32 = 0x8000_1000;
        const PI: u32 = BASE;
        const EPI: u32 = BASE + 0x100;

        fn jal(pc: u32, target: u32) -> u32 {
            assert_eq!((pc + 4) & 0xf000_0000, target & 0xf000_0000);
            0x0c00_0000 | (target >> 2 & 0x03ff_ffff)
        }

        fn pi_words(entry: u32, epi: u32) -> Vec<u32> {
            vec![
                0x27bd_ffe0,
                0xafbf_001c,
                0x0080_4021,
                0xa105_0002,
                0xa100_0003,
                0x8fa9_0030,
                0xad09_0008,
                0xad07_000c,
                0x8faa_0034,
                0xad0a_0010,
                0x8fab_0038,
                0xad0b_0004,
                0x0100_2821,
                0x3c04_8000,
                jal(entry + 14 * 4, epi),
                0x00c0_3021,
            ]
        }

        fn epi_words() -> [u32; 15] {
            [
                0x3c02_8030,
                0x8c42_1000,
                0x27bd_ffe8,
                0xafb0_0010,
                0x00a0_8021,
                0x1440_0002,
                0xafbf_0014,
                0x0800_0500,
                0x2402_ffff,
                0x14c0_0002,
                0xae04_0014,
                0x0800_0504,
                0x2402_000f,
                0x2402_0010,
                0xa602_0000,
            ]
        }

        fn fixture() -> (Vec<u32>, Cfg, FactDb) {
            let mut words = vec![0; 96];
            let pi = pi_words(PI, EPI);
            words[..pi.len()].copy_from_slice(&pi);
            words[64..79].copy_from_slice(&epi_words());
            let mut cfg = Cfg {
                bank: "resident".into(),
                word_class: BTreeMap::new(),
                blocks: vec![
                    BasicBlock {
                        start_va: PI,
                        end_va: PI + (pi.len() as u32) * 4,
                        terminator: BlockTerminator::Call {
                            target: EPI,
                            next: PI + (pi.len() as u32) * 4,
                        },
                    },
                    BasicBlock {
                        start_va: EPI,
                        end_va: EPI + 15 * 4,
                        terminator: BlockTerminator::Fallthrough { next: EPI + 15 * 4 },
                    },
                ],
                direct_calls: vec![(PI + 14 * 4, EPI)],
                tail_transfers: vec![],
                indirect_sites: vec![],
                plain_delay_entry_aliases: vec![],
                unsupported_delay_entries: vec![],
                rejected_transfer_targets: Vec::new(),
                proven_roots: vec![PI, EPI],
            };
            for pc in (PI..PI + (pi.len() as u32) * 4).step_by(4) {
                cfg.word_class.insert(pc, WordClass::ProvenCode);
            }
            for pc in (EPI..EPI + 15 * 4).step_by(4) {
                cfg.word_class.insert(pc, WordClass::ProvenCode);
            }

            let mut facts = FactDb::new();
            let end = BASE + (words.len() as u32) * 4;
            let executable = facts.insert(Fact::ExecutableRange {
                bank: "resident".into(),
                va_start: BASE,
                va_end: end,
            });
            facts
                .conclude(
                    executable_range_subject("resident", BASE, end),
                    ProofState::Proven,
                    vec![executable],
                    "test executable authority",
                )
                .unwrap();
            for pc in [PI, EPI] {
                let target = BankAddr::new("resident", pc);
                let claim = facts.insert(Fact::FunctionEntryClaim {
                    target: target.clone(),
                    detector: CandidateDetector::JalTarget,
                    evidence: FunctionEntryEvidence::DirectJal {
                        call_site: BankAddr::new("resident", pc.wrapping_sub(4)),
                    },
                    proposed_state: ProofState::Proven,
                });
                facts
                    .conclude(
                        function_entry_subject(&target),
                        ProofState::Proven,
                        vec![claim],
                        "test root authority",
                    )
                    .unwrap();
            }
            (words, cfg, facts)
        }

        #[test]
        fn classifies_only_relational_wrapper_shape() {
            let (words, cfg, facts) = fixture();
            assert_eq!(
                classify_os_pi_start_dma_candidate("resident", &words, BASE, &cfg, &facts),
                OsPiStartDmaCandidateClassification::Candidate(OsPiStartDmaShapeCandidate {
                    bank: "resident".into(),
                    vram: PI,
                    os_epi_start_dma_shape_vram: EPI,
                    device_base: OsPiDeviceBasePrerequisite::UnresolvedCartHandleAndDeviceBase,
                })
            );
        }

        #[test]
        fn wrong_message_field_target_stays_open() {
            let (mut words, cfg, facts) = fixture();
            words[6] = 0xad09_000c;
            assert!(matches!(
                classify_os_pi_start_dma_candidate("resident", &words, BASE, &cfg, &facts),
                OsPiStartDmaCandidateClassification::Open(
                    OsPiStartDmaCandidateOpenReason::NonUniqueOsPiStartDmaShape { candidates }
                ) if candidates.is_empty()
            ));
        }

        #[test]
        fn stale_cfg_edge_cannot_classify_a_wrong_machine_call_target() {
            let (mut words, cfg, facts) = fixture();
            words[14] = jal(PI + 14 * 4, EPI + 4);
            assert!(matches!(
                classify_os_pi_start_dma_candidate("resident", &words, BASE, &cfg, &facts),
                OsPiStartDmaCandidateClassification::Open(
                    OsPiStartDmaCandidateOpenReason::NonUniqueOsPiStartDmaShape { candidates }
                ) if candidates.is_empty()
            ));
        }

        #[test]
        fn stale_straight_line_block_cannot_hide_an_earlier_branch() {
            let (mut words, cfg, facts) = fixture();
            words[13] = 0x1000_0001;
            assert!(matches!(
                classify_os_pi_start_dma_candidate("resident", &words, BASE, &cfg, &facts),
                OsPiStartDmaCandidateClassification::Open(
                    OsPiStartDmaCandidateOpenReason::NonUniqueOsPiStartDmaShape { candidates }
                ) if candidates.is_empty()
            ));
        }

        #[test]
        fn unmodeled_gpr_writer_clobbers_a_stale_direction_tag() {
            let (mut words, cfg, facts) = fixture();
            words[13] = 0x9326_0000; // lbu a2,0(t9)
            assert!(matches!(
                classify_os_pi_start_dma_candidate("resident", &words, BASE, &cfg, &facts),
                OsPiStartDmaCandidateClassification::Open(
                    OsPiStartDmaCandidateOpenReason::NonUniqueOsPiStartDmaShape { candidates }
                ) if candidates.is_empty()
            ));
        }

        #[test]
        fn unmodeled_width_or_aliasing_store_stays_open() {
            let (mut words, cfg, facts) = fixture();
            words[13] = 0xa720_0000; // sh zero,0(t9)
            assert!(matches!(
                classify_os_pi_start_dma_candidate("resident", &words, BASE, &cfg, &facts),
                OsPiStartDmaCandidateClassification::Open(
                    OsPiStartDmaCandidateOpenReason::NonUniqueOsPiStartDmaShape { candidates }
                ) if candidates.is_empty()
            ));
        }

        #[test]
        fn cfg_call_block_terminator_must_match_exactly() {
            let (words, mut cfg, facts) = fixture();
            cfg.blocks[0].terminator = BlockTerminator::Call {
                target: EPI,
                next: PI + 15 * 4,
            };
            assert!(matches!(
                classify_os_pi_start_dma_candidate("resident", &words, BASE, &cfg, &facts),
                OsPiStartDmaCandidateClassification::Open(
                    OsPiStartDmaCandidateOpenReason::NonUniqueOsPiStartDmaShape { candidates }
                ) if candidates.is_empty()
            ));
        }

        #[test]
        fn every_candidate_classifier_cap_is_loud_and_sampled() {
            let (words, cfg, facts) = fixture();
            let cases = [
                (
                    OsPiShapeLimits {
                        roots: 1,
                        ..DEFAULT_PI_SHAPE_LIMITS
                    },
                    OsPiCandidateLimitKind::Roots,
                    2,
                    1,
                    PI,
                ),
                (
                    OsPiShapeLimits {
                        calls: 0,
                        ..DEFAULT_PI_SHAPE_LIMITS
                    },
                    OsPiCandidateLimitKind::DirectCalls,
                    1,
                    0,
                    PI + 14 * 4,
                ),
                (
                    OsPiShapeLimits {
                        blocks: 1,
                        ..DEFAULT_PI_SHAPE_LIMITS
                    },
                    OsPiCandidateLimitKind::Blocks,
                    2,
                    1,
                    PI,
                ),
                (
                    OsPiShapeLimits {
                        work: 1,
                        ..DEFAULT_PI_SHAPE_LIMITS
                    },
                    OsPiCandidateLimitKind::Work,
                    16,
                    1,
                    PI,
                ),
            ];
            for (limits, kind, observed, cap, first_sample) in cases {
                assert!(matches!(
                    classify_os_pi_start_dma_candidate_with_limits(
                        "resident", &words, BASE, &cfg, &facts, limits
                    ),
                    OsPiStartDmaCandidateClassification::Open(
                        OsPiStartDmaCandidateOpenReason::LimitHit {
                            kind: actual_kind,
                            observed: actual_observed,
                            cap: actual_cap,
                            samples,
                        }
                    ) if actual_kind == kind
                        && actual_observed == observed
                        && actual_cap == cap
                        && samples.first() == Some(&first_sample)
                ));
            }
        }

        #[test]
        fn ambiguous_epi_target_stays_open() {
            let (mut words, mut cfg, mut facts) = fixture();
            let second_epi = BASE + 0x140;
            words[80..95].copy_from_slice(&epi_words());
            cfg.proven_roots.push(second_epi);
            cfg.blocks.push(BasicBlock {
                start_va: second_epi,
                end_va: second_epi + 15 * 4,
                terminator: BlockTerminator::Fallthrough {
                    next: second_epi + 15 * 4,
                },
            });
            for pc in (second_epi..second_epi + 15 * 4).step_by(4) {
                cfg.word_class.insert(pc, WordClass::ProvenCode);
            }
            let target = BankAddr::new("resident", second_epi);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: target.clone(),
                detector: CandidateDetector::JalTarget,
                evidence: FunctionEntryEvidence::DirectJal {
                    call_site: BankAddr::new("resident", second_epi - 4),
                },
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&target),
                    ProofState::Proven,
                    vec![claim],
                    "test second root authority",
                )
                .unwrap();
            assert_eq!(
                classify_os_pi_start_dma_candidate("resident", &words, BASE, &cfg, &facts),
                OsPiStartDmaCandidateClassification::Open(
                    OsPiStartDmaCandidateOpenReason::NonUniqueOsEPiStartDmaShape {
                        candidates: vec![EPI, second_epi],
                    }
                )
            );
        }

        #[test]
        fn unreachable_image_lookalike_is_not_a_candidate() {
            let (words, mut cfg, facts) = fixture();
            cfg.proven_roots.retain(|root| *root != PI);
            cfg.blocks.retain(|block| block.start_va != PI);
            cfg.direct_calls.clear();
            assert!(matches!(
                classify_os_pi_start_dma_candidate("resident", &words, BASE, &cfg, &facts),
                OsPiStartDmaCandidateClassification::Open(
                    OsPiStartDmaCandidateOpenReason::NonUniqueOsPiStartDmaShape { candidates }
                ) if candidates.is_empty()
            ));
        }
    }

    #[test]
    fn si_device_busy_is_unique_and_invariant_sensitive() {
        let base = 0x8000_1000;
        let expected = base + 8;
        let mut words = vec![0, 0];
        words.extend([
            0x3c02_a480,
            0x3442_0018,
            0x8c42_0000,
            0x3042_0003,
            0x03e0_0008,
            0x0002_102b,
        ]);
        words.extend([0; 5]);
        assert_eq!(
            discover_si_device_busy_host_binding(&words, base).unwrap(),
            HostBinding {
                symbol: HostBindingSymbol::OsSiDeviceBusy,
                vram: expected,
            }
        );

        for index in 2..8 {
            let mut broken = words.clone();
            broken[index] ^= if index == 7 { 2 } else { 1 };
            assert!(matches!(
                discover_si_device_busy_host_binding(&broken, base),
                Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                    symbol: HostBindingSymbol::OsSiDeviceBusy,
                    candidates,
                }) if candidates.is_empty()
            ));
        }
        words.extend_from_slice(&[
            0x3c02_a480,
            0x3442_0018,
            0x8c42_0000,
            0x3042_0003,
            0x03e0_0008,
            0x0002_102b,
        ]);
        words.extend([0; 5]);
        assert!(matches!(
            discover_si_device_busy_host_binding(&words, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsSiDeviceBusy,
                candidates,
            }) if candidates.len() == 2
        ));
    }

    #[test]
    fn wm_host_status_effect_catalog_is_explicit_for_every_symbol() {
        let symbols = WM_BLOCK_RUNTIME_HOST_SYMBOLS;
        assert_eq!(symbols.len(), 15);
        for symbol in symbols {
            assert_eq!(
                symbol.current_status_effect(),
                HostCurrentStatusEffect::CBridgeRuntimeEnforcedPreservesBev
            );
            assert_eq!(
                symbol.spawned_status_effect(),
                if symbol == HostBindingSymbol::OsCreateThread {
                    HostSpawnedStatusEffect::GeneratedSavedSrPostEretClearsBev
                } else {
                    HostSpawnedStatusEffect::None
                }
            );
        }
    }

    fn jal(pc: u32, target: u32) -> u32 {
        assert_eq!((pc + 4) & 0xf000_0000, target & 0xf000_0000);
        0x0c00_0000 | (target >> 2 & 0x03ff_ffff)
    }

    const EARLY_SP_BASE: u32 = 0x8000_1000;
    const EARLY_SP_DMA: u32 = 0x8000_1820;
    const EARLY_SP_BUSY: u32 = 0x8000_1830;
    const EARLY_SP_STATUS: u32 = 0x8000_1840;

    fn early_sp_task_load() -> [u32; 87] {
        let call = |target| jal(EARLY_SP_BASE, target);
        let mut words = [0; 87];
        // Synthetic o32 encoding of the task flow documented in the public
        // Functions Reference (osSpTaskLoad, OSTask) and docs/DESIGN.md.
        words[..28].copy_from_slice(&[
            0x27bd_ffe0,       // addiu sp, sp, -0x20
            0xafbf_0018,       // sw ra, 0x18(sp)
            0xafa4_0020,       // sw a0, 0x20(sp)
            call(0x8000_1800), // prepare physical task
            0x8fa4_0020,       // lw a0, 0x20(sp)
            0xafa2_001c,       // sw v0, 0x1c(sp)
            0x8faa_0020,       // lw t2, 0x20(sp)
            0x8d4b_0004,       // lw t3, 4(t2)
            0x316c_0001,       // andi t4, t3, OS_TASK_YIELDED
            0x1180_0008,       // beqz t4, clear_yielded
            0,
            0x8fad_001c,       // lw t5, 0x1c(sp)
            0x8dae_0038,       // lw t6, 0x38(t5)
            0x8daf_003c,       // lw t7, 0x3c(t5)
            0xadae_0018,       // sw t6, 0x18(t5)
            0xadaf_001c,       // sw t7, 0x1c(t5)
            0,
            0,
            0x8faa_0020,       // clear_yielded: lw t2, 0x20(sp)
            0x8d4b_0004,       // lw t3, 4(t2)
            0x2401_fffe,       // addiu at, zero, -2
            0x0161_6024,       // and t4, t3, at
            0xad4c_0004,       // sw t4, 4(t2)
            0x8fa4_001c,       // lw a0, 0x1c(sp)
            call(0x8000_1804), // write back task header
            0x2405_0040,       // addiu a1, zero, 0x40
            call(EARLY_SP_STATUS),
            0x2404_2b00,       // addiu a0, zero, 0x2b00
        ]);
        words[50..80].copy_from_slice(&[
            0x3c04_0400,       // retry_pc: lui a0, 0x0400
            call(0x8000_1808), // set SP PC
            0x3484_1000,       // ori a0, a0, 0x1000
            0x1440_fffc,       // bnez v0, retry_pc
            0,
            0x2404_0001,       // retry_header: addiu a0, zero, 1
            0x3c05_0400,       // lui a1, 0x0400
            0x34a5_0fc0,       // ori a1, a1, 0x0fc0
            0x8fa6_001c,       // lw a2, 0x1c(sp)
            call(EARLY_SP_DMA),
            0x2407_0040,       // addiu a3, zero, 0x40
            0x1440_fff9,       // bnez v0, retry_header
            0,
            call(EARLY_SP_BUSY),
            0,
            0x1040_0005,       // beqz v0, retry_boot
            0,
            call(EARLY_SP_BUSY), // poll_busy
            0,
            0x1440_fffd,       // bnez v0, poll_busy
            0,
            0x8fad_001c,       // retry_boot: lw t5, 0x1c(sp)
            0x2404_0001,       // addiu a0, zero, 1
            0x3c05_0400,       // lui a1, 0x0400
            0x34a5_1000,       // ori a1, a1, 0x1000
            0x8da6_0008,       // lw a2, 8(t5)
            call(EARLY_SP_DMA),
            0x8da7_000c,       // lw a3, 12(t5)
            0x1440_fff8,       // bnez v0, retry_boot
            0,
        ]);
        words[84..].copy_from_slice(&[0x8fbf_0018, 0x03e0_0008, 0x27bd_0020]);
        words
    }

    #[test]
    fn early_sp_task_load_resolves_load_start_go_and_yield() {
        let load = early_sp_task_load();
        let (start_go, task_yield, _) = early_sp_siblings();
        let words = [load.as_slice(), &start_go, &task_yield].concat();
        let start_go_vram = EARLY_SP_BASE + load.len() as u32 * 4;
        let yield_vram = start_go_vram + start_go.len() as u32 * 4;
        let outcomes = probe_wm_block_runtime_host_bindings(&words, EARLY_SP_BASE);
        for (symbol, vram) in [
            (HostBindingSymbol::OsSpTaskLoad, EARLY_SP_BASE),
            (HostBindingSymbol::OsSpTaskStartGo, start_go_vram),
            (HostBindingSymbol::OsSpTaskYield, yield_vram),
        ] {
            assert_eq!(
                outcomes.iter().find(|(candidate, _)| *candidate == symbol),
                Some(&(symbol, HostBindingProbeOutcome::Resolved { vram })),
                "{symbol:?}"
            );
        }
        assert!(is_sp_task_load(&load));
    }

    #[test]
    fn early_sp_task_load_matches_dma_addresses_in_call_delay_slots() {
        let mut load = early_sp_task_load();
        load.swap(57, 60);
        load.swap(74, 77);
        assert!(is_sp_task_load(&load));
    }

    #[test]
    fn early_sp_task_load_rejects_missing_semantic_steps() {
        let load = early_sp_task_load();
        assert!(is_sp_task_load(&load));
        for (step, index, instruction) in [
            ("yielded flag test", 8, 0),
            ("yielded flag clear", 21, 0),
            ("yielded flag store", 22, 0),
            ("status command", 27, 0x2404_2b01),
            ("header DMA destination", 57, 0x34a5_0fc8),
            ("header DMA size", 60, 0x2407_0048),
            ("boot DMA destination", 74, 0x34a5_1008),
            ("missing boot DMA address low half", 74, 0),
            ("DMA helper identity", 76, jal(EARLY_SP_BASE, 0x8000_1824)),
            ("boot DMA size in the call delay slot", 77, 0x8da7_0010),
            ("return", 85, 0),
        ] {
            let mut broken = load;
            broken[index] = instruction;
            assert!(!is_sp_task_load(&broken), "matched without {step}");
        }

        let mut without_busy = load;
        without_busy[65] = 0;
        without_busy[69] = 0;
        assert!(!is_sp_task_load(&without_busy), "matched without busy poll");
    }

    fn later_sp_task_load() -> [u32; 104] {
        let call = |target| jal(EARLY_SP_BASE, target);
        let mut words = [0; 104];
        // Synthetic o32 encoding of the later spilled `osSpTaskLoad` from the
        // public Functions Reference (`osSpTaskLoad`, `OSTask`) and
        // `docs/DESIGN.md`: adds the `OS_TASK_LOADABLE` (`0x4`) branch inside
        // the yielded path and `== -1` retry loops around `__osSpSetPc` and
        // both `__osSpRawStartDma` calls.
        words[..37].copy_from_slice(&[
            0x27bd_ffe0,       // addiu sp, sp, -0x20
            0xafbf_0018,       // sw ra, 0x18(sp)
            0xafa4_0020,       // sw a0, 0x20(sp)
            call(0x8000_1800), // prepare physical task
            0x8fa4_0020,       // lw a0, 0x20(sp)
            0xafa2_001c,       // sw v0, 0x1c(sp)
            0x8faa_0020,       // lw t2, 0x20(sp)
            0x8d4b_0004,       // lw t3, 4(t2)
            0x316c_0001,       // andi t4, t3, OS_TASK_YIELDED
            0x1180_0016,       // beqz t4, writeback
            0,
            0x8fad_001c,       // lw t5, 0x1c(sp)
            0x8dae_0038,       // lw t6, 0x38(t5)
            0x8daf_003c,       // lw t7, 0x3c(t5)
            0xadae_0018,       // sw t6, 0x18(t5)
            0xadaf_001c,       // sw t7, 0x1c(t5)
            0,
            0,
            0x8faa_0020,       // clear_yielded: lw t2, 0x20(sp)
            0x8d4b_0004,       // lw t3, 4(t2)
            0x2401_fffe,       // addiu at, zero, -2
            0x0161_6024,       // and t4, t3, at
            0xad4c_0004,       // sw t4, 4(t2)
            0x8faa_0020,       // lw t2, 0x20(sp)
            0x8d4b_0004,       // lw t3, 4(t2)
            0x316c_0004,       // andi t4, t3, OS_TASK_LOADABLE
            0x1180_0005,       // beqz t4, writeback
            0,
            0x8fad_001c,       // lw t5, 0x1c(sp)
            0x8dae_0038,       // lw t6, 0x38(t5)
            0x25ce_0bf8,       // addiu t6, t6, 0x0bf8
            0xadae_0010,       // sw t6, 0x10(t5)
            0x8fa4_001c,       // writeback: lw a0, 0x1c(sp)
            call(0x8000_1804), // write back task header
            0x2405_0040,       // addiu a1, zero, 0x40
            call(EARLY_SP_STATUS),
            0x2404_2b00,       // addiu a0, zero, 0x2b00
        ]);
        words[58..91].copy_from_slice(&[
            0x3c04_0400,       // retry_pc: lui a0, 0x0400
            call(0x8000_1808), // set SP PC
            0x3484_1000,       // ori a0, a0, 0x1000
            0x2401_ffff,       // addiu at, zero, -1
            0x1041_fffb,       // beq v0, at, retry_pc
            0,
            0x2404_0001,       // retry_header: addiu a0, zero, 1
            0x3c05_0400,       // lui a1, 0x0400
            0x34a5_0fc0,       // ori a1, a1, 0x0fc0
            0x8fa6_001c,       // lw a2, 0x1c(sp)
            call(EARLY_SP_DMA),
            0x2407_0040,       // addiu a3, zero, 0x40
            0x2401_ffff,       // addiu at, zero, -1
            0x1041_fff8,       // beq v0, at, retry_header
            0,
            call(EARLY_SP_BUSY),
            0,
            0x1040_0005,       // beqz v0, retry_boot
            0,
            call(EARLY_SP_BUSY), // poll_busy
            0,
            0x1440_fffd,       // bnez v0, poll_busy
            0,
            0x8fad_001c,       // retry_boot: lw t5, 0x1c(sp)
            0x2404_0001,       // addiu a0, zero, 1
            0x3c05_0400,       // lui a1, 0x0400
            0x34a5_1000,       // ori a1, a1, 0x1000
            0x8da6_0008,       // lw a2, 8(t5)
            call(EARLY_SP_DMA),
            0x8da7_000c,       // lw a3, 12(t5)
            0x2401_ffff,       // addiu at, zero, -1
            0x1041_fff7,       // beq v0, at, retry_boot
            0,
        ]);
        words[101..].copy_from_slice(&[0x8fbf_0018, 0x03e0_0008, 0x27bd_0020]);
        words
    }

    fn early_sp_siblings() -> ([u32; 15], [u32; 7], [u32; 19]) {
        let start_go = [
            0x27bd_ffe8,
            0xafbf_0014,
            jal(EARLY_SP_BASE, EARLY_SP_BUSY),
            0xafa4_0018,
            0x1040_0005, // beqz v0, start
            0,
            jal(EARLY_SP_BASE, EARLY_SP_BUSY),
            0,
            0x1440_fffd, // bnez v0, poll
            0,
            jal(EARLY_SP_BASE, EARLY_SP_STATUS),
            0x2404_0125,
            0x8fbf_0014,
            0x03e0_0008,
            0x27bd_0018,
        ];
        let task_yield = [
            0x27bd_ffe8,
            0xafbf_0014,
            jal(EARLY_SP_BASE, EARLY_SP_STATUS),
            0x2404_0400,
            0x8fbf_0014,
            0x03e0_0008,
            0x27bd_0018,
        ];
        let task_yielded = [
            0x27bd_ffe8,
            0xafb0_0010,
            0xafbf_0014,
            jal(EARLY_SP_BASE, 0x8000_1850),
            0x0080_8021,
            0x0002_2202,
            0x3042_0080,
            0x1040_0006,
            0x3084_0001,
            0x8e02_0004,
            0x2403_fffd,
            0x0044_1025,
            0x0043_1024,
            0xae02_0004,
            0x0080_1021,
            0x8fbf_0014,
            0x8fb0_0010,
            0x03e0_0008,
            0x27bd_0018,
        ];
        (start_go, task_yield, task_yielded)
    }

    #[test]
    fn later_sp_task_load_resolves_load_start_go_yield_and_yielded() {
        let load = later_sp_task_load();
        let (start_go, task_yield, task_yielded) = early_sp_siblings();
        let expected_helpers = (
            jal_field(jal(EARLY_SP_BASE, EARLY_SP_BUSY)).unwrap(),
            jal_field(jal(EARLY_SP_BASE, EARLY_SP_STATUS)).unwrap(),
        );
        assert!(is_sp_task_load(&load));
        assert_eq!(extract_sp_task_load_helpers(&load), Some(expected_helpers));

        let mut swapped = load;
        swapped.swap(66, 69);
        swapped.swap(84, 87);
        assert!(is_sp_task_load(&swapped));
        assert_eq!(
            extract_sp_task_load_helpers(&swapped),
            Some(expected_helpers)
        );

        let words = [
            load.as_slice(),
            &start_go,
            &task_yield,
            &task_yielded,
        ]
        .concat();
        let start_go_vram = EARLY_SP_BASE + load.len() as u32 * 4;
        let yield_vram = start_go_vram + start_go.len() as u32 * 4;
        let yielded_vram = yield_vram + task_yield.len() as u32 * 4;
        let expected = vec![
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskLoad,
                vram: EARLY_SP_BASE,
            },
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskStartGo,
                vram: start_go_vram,
            },
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskYield,
                vram: yield_vram,
            },
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskYielded,
                vram: yielded_vram,
            },
        ];
        assert_eq!(
            discover_rsp_task_host_bindings(&words, EARLY_SP_BASE).unwrap(),
            expected
        );
        let outcomes = probe_wm_block_runtime_host_bindings(&words, EARLY_SP_BASE);
        for binding in &expected {
            assert_eq!(
                outcomes
                    .iter()
                    .find(|(candidate, _)| *candidate == binding.symbol),
                Some(&(
                    binding.symbol,
                    HostBindingProbeOutcome::Resolved { vram: binding.vram }
                )),
                "{:?}",
                binding.symbol
            );
        }
    }

    #[test]
    fn later_sp_task_load_rejects_missing_semantic_steps() {
        let load = later_sp_task_load();
        assert!(is_sp_task_load(&load));
        for (step, index, instruction) in [
            ("yielded flag test", 8, 0),
            ("yielded flag clear", 21, 0),
            ("yielded flag store", 22, 0),
            ("status command", 36, 0x2404_2b01),
            ("header DMA destination", 66, 0x34a5_0fc8),
            ("header DMA size", 69, 0x2407_0048),
            ("boot DMA destination", 84, 0x34a5_1008),
            ("missing boot DMA address low half", 84, 0),
            ("DMA helper identity", 86, jal(EARLY_SP_BASE, 0x8000_1824)),
            ("boot DMA size in the call delay slot", 87, 0x8da7_0010),
            ("return", 102, 0),
        ] {
            let mut broken = load;
            broken[index] = instruction;
            assert!(!is_sp_task_load(&broken), "matched without {step}");
        }

        // Removing the busy poll leaves only the `== -1` retry loops around
        // set-PC and both DMAs; none of them may spoof the busy helper.
        let mut without_busy = load;
        without_busy[75] = 0;
        without_busy[79] = 0;
        assert!(!is_sp_task_load(&without_busy), "matched without busy poll");
    }

    #[test]
    fn sp_task_load_resolves_in_final_130_words_of_image() {
        let early = early_sp_task_load();
        let later = later_sp_task_load();
        let (start_go, task_yield, task_yielded) = early_sp_siblings();

        // 1. Exact 87-word image with zero trailing padding: probe resolves
        //    OsSpTaskLoad and extracts helpers without panicking on a <131 tail.
        let solo_outcomes = probe_wm_block_runtime_host_bindings(&early, EARLY_SP_BASE);
        assert_eq!(
            solo_outcomes
                .iter()
                .find(|(symbol, _)| *symbol == HostBindingSymbol::OsSpTaskLoad),
            Some(&(
                HostBindingSymbol::OsSpTaskLoad,
                HostBindingProbeOutcome::Resolved {
                    vram: EARLY_SP_BASE,
                }
            ))
        );
        for derived in [
            HostBindingSymbol::OsSpTaskStartGo,
            HostBindingSymbol::OsSpTaskYield,
        ] {
            assert_eq!(
                solo_outcomes
                    .iter()
                    .find(|(symbol, _)| *symbol == derived),
                Some(&(derived, HostBindingProbeOutcome::Absent)),
                "{derived:?} should be evaluated (Absent), not NotReached"
            );
        }

        // 2. Siblings precede an 87-word tail-aligned early osSpTaskLoad (the
        //    load sits strictly within the final 87 words, < 131 from end).
        let tail_early = [
            start_go.as_slice(),
            &task_yield,
            &task_yielded,
            &early,
        ]
        .concat();
        let yield_vram = EARLY_SP_BASE + start_go.len() as u32 * 4;
        let yielded_vram = yield_vram + task_yield.len() as u32 * 4;
        let load_vram = yielded_vram + task_yielded.len() as u32 * 4;
        let expected_tail_early = vec![
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskLoad,
                vram: load_vram,
            },
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskStartGo,
                vram: EARLY_SP_BASE,
            },
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskYield,
                vram: yield_vram,
            },
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskYielded,
                vram: yielded_vram,
            },
        ];
        assert_eq!(
            discover_rsp_task_host_bindings(&tail_early, EARLY_SP_BASE).unwrap(),
            expected_tail_early
        );
        let probe_tail_early = probe_wm_block_runtime_host_bindings(&tail_early, EARLY_SP_BASE);
        for binding in &expected_tail_early {
            assert_eq!(
                probe_tail_early
                    .iter()
                    .find(|(symbol, _)| *symbol == binding.symbol),
                Some(&(
                    binding.symbol,
                    HostBindingProbeOutcome::Resolved { vram: binding.vram }
                )),
                "tail early probe {:?}",
                binding.symbol
            );
        }

        // 3. Tight 109-word image with zero trailing padding: early load at 0,
        //    start_go in the middle, and 7-word task_yield at the very tail.
        let tight = [early.as_slice(), &start_go, &task_yield].concat();
        assert_eq!(tight.len(), 109);
        let tight_start_vram = EARLY_SP_BASE + early.len() as u32 * 4;
        let tight_yield_vram = tight_start_vram + start_go.len() as u32 * 4;
        let tight_outcomes = probe_wm_block_runtime_host_bindings(&tight, EARLY_SP_BASE);
        for (symbol, vram) in [
            (HostBindingSymbol::OsSpTaskLoad, EARLY_SP_BASE),
            (HostBindingSymbol::OsSpTaskStartGo, tight_start_vram),
            (HostBindingSymbol::OsSpTaskYield, tight_yield_vram),
        ] {
            assert_eq!(
                tight_outcomes
                    .iter()
                    .find(|(candidate, _)| *candidate == symbol),
                Some(&(symbol, HostBindingProbeOutcome::Resolved { vram })),
                "tight 109-word probe {symbol:?}"
            );
        }

        // 4. Tail-aligned 104-word later-build spilled osSpTaskLoad (< 131 from end).
        let tail_later = [
            start_go.as_slice(),
            &task_yield,
            &task_yielded,
            &later,
        ]
        .concat();
        assert_eq!(
            discover_rsp_task_host_bindings(&tail_later, EARLY_SP_BASE).unwrap(),
            expected_tail_early
        );

        // 5. External-reference helper extraction also succeeds when osSpTaskLoad
        //    lies within the final 130 words (duplicated start_go forces the
        //    validated-external path to use `context.sp_helpers`).
        let mut ext_image = [start_go.as_slice(), &[0; 4], &start_go, &early].concat();
        let ext_load_vram = EARLY_SP_BASE + (start_go.len() * 2 + 4) as u32 * 4;
        let ext_load_index = ((ext_load_vram - EARLY_SP_BASE) / 4) as usize;
        assert!(ext_image.len() - ext_load_index < 131);
        let external = ExternalSymbolTable::new("test/tail-load")
            .with(HostBindingSymbol::OsSpTaskStartGo, EARLY_SP_BASE);
        let resolved = discover_wm_block_runtime_host_bindings_with_external_reference(
            &ext_image,
            EARLY_SP_BASE,
            &external,
        )
        .unwrap();
        assert!(resolved.contains(&ResolvedHostBinding {
            symbol: HostBindingSymbol::OsSpTaskLoad,
            vram: ext_load_vram,
            provenance: ResolutionProvenance::ByRecognizer,
        }));
        assert!(resolved.contains(&ResolvedHostBinding {
            symbol: HostBindingSymbol::OsSpTaskStartGo,
            vram: EARLY_SP_BASE,
            provenance: ResolutionProvenance::ExternalReferenceValidated {
                source: "test/tail-load".to_string(),
            },
        }));

        // 6. A truncated tail missing `jr $ra` is still rejected.
        ext_image.truncate(ext_image.len() - 2);
        let truncated_outcomes =
            probe_wm_block_runtime_host_bindings(&ext_image, EARLY_SP_BASE);
        assert_eq!(
            truncated_outcomes
                .iter()
                .find(|(symbol, _)| *symbol == HostBindingSymbol::OsSpTaskLoad),
            Some(&(
                HostBindingSymbol::OsSpTaskLoad,
                HostBindingProbeOutcome::Absent
            ))
        );
    }

    #[test]
    fn set_timer_does_not_bleed_into_following_leaf_return() {
        let base = 0x8000_2000;
        let mut words = vec![0u32; 100];
        words[0] = 0x27bd_ffe0; // addiu sp, sp, -32
        words[1] = 0x8fa2_0030; // lw v0, 48(sp) (countdown hi)
        words[2] = 0x8fa3_0034; // lw v1, 52(sp) (countdown lo)
        words[4] = 0x0080_8021; // move s0, a0
        words[8] = 0xae00_0000; // sw zero, 0(s0)
        words[9] = 0xae00_0004; // sw zero, 4(s0)
        words[10] = 0xae06_0010; // sw a2, 16(s0)
        words[11] = 0xae07_0014; // sw a3, 20(s0)
        words[12] = 0xae02_0008; // sw v0, 8(s0)
        words[13] = 0xae03_000c; // sw v1, 12(s0)
        words[14] = 0x8fa4_0038; // lw a0, 56(sp) (queue)
        words[15] = 0x8fa5_003c; // lw a1, 60(sp) (mesg)
        words[17] = 0xae04_0018; // sw a0, 24(s0)
        words[20] = 0xae02_0010; // sw v0, 16(s0) (one-shot reload)
        words[21] = 0xae03_0014; // sw v1, 20(s0)
        words[24] = 0xae05_001c; // sw a1, 28(s0)
        words[58] = jal(base + 58 * 4, base + 0x1000);
        words[59] = 0x0200_2021; // move a0, s0
        words[73] = 0x03e0_0008; // jr ra
        words[74] = 0x27bd_0020; // addiu sp, sp, 32
        // Following leaf function with no stack references and its own `jr ra`.
        words[95] = 0x03e0_0008;

        assert_eq!(
            discover_timer_host_bindings(&words, base).unwrap(),
            vec![HostBinding {
                symbol: HostBindingSymbol::OsSetTimer,
                vram: base,
            }]
        );

        // Pre-return frame restore with an intervening return-value move also matches.
        let mut pre_return = words.clone();
        pre_return[72] = 0x27bd_0020; // addiu sp, sp, 32
        pre_return[73] = 0x0000_1025; // move v0, zero
        pre_return[74] = 0x03e0_0008; // jr ra
        assert_eq!(
            discover_timer_host_bindings(&pre_return, base).unwrap(),
            vec![HostBinding {
                symbol: HostBindingSymbol::OsSetTimer,
                vram: base,
            }]
        );

        // Corrupting `jr ra` leaves the frame restore orphaned 21 words before
        // the next leaf function's `jr ra`, which must be rejected.
        let mut broken = words;
        broken[73] ^= 1;
        assert!(matches!(
            discover_timer_host_bindings(&broken, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsSetTimer,
                candidates,
            }) if candidates.is_empty()
        ));
    }

    fn create_thread_fixture(pc: u32) -> [u32; 42] {
        let mut words = [0; 42];
        words[0] = 0x27bd_ffe8;
        words[2] = 0x0080_9821;
        words[7] = 0x2402_0001;
        words[8] = 0x00e0_4825;
        words[10] = 0xae62_0100;
        words[11] = 0xae63_0104;
        words[12] = 0xae62_0118;
        words[13] = 0xae62_0128;
        words[14] = 0xae65_0014;
        words[15] = 0xae60_0000;
        words[16] = 0xae60_0008;
        words[17] = 0xae66_011c;
        words[18] = 0xae68_0038;
        words[19] = 0xae69_003c;
        words[20] = 0xae64_012c;
        words[21] = 0xae60_0018;
        words[22] = 0xa662_0010;
        words[23] = 0xa660_0012;
        words[24] = 0x8fa2_002c;
        words[25] = 0xae62_0004;
        words[32] = 0x8fab_0028;
        words[34] = 0xae6a_00f0;
        words[35] = 0xae6b_00f4;
        words[38] = jal(pc + 38 * 4, pc + 0x1000);
        words[40] = 0x03e0_0008;
        words[41] = 0;
        words
    }

    #[test]
    fn create_thread_role_is_unique_absent_or_ambiguous() {
        let base = 0x8040_1000;
        let fixture = create_thread_fixture(base + 8);
        let mut words = vec![0, 0];
        words.extend(fixture);
        assert_eq!(
            discover_os_create_thread_host_binding(&words, base).unwrap(),
            HostBinding {
                symbol: HostBindingSymbol::OsCreateThread,
                vram: base + 8,
            }
        );

        let mut absent = words.clone();
        absent[2 + 14] ^= 1;
        assert!(matches!(
            discover_os_create_thread_host_binding(&absent, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsCreateThread,
                candidates,
            }) if candidates.is_empty()
        ));

        words.extend(fixture);
        assert!(matches!(
            discover_os_create_thread_host_binding(&words, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsCreateThread,
                candidates,
            }) if candidates.len() == 2
        ));
    }

    #[test]
    fn structural_roles_produce_addresses_without_address_signatures() {
        let base = 0x8000_0000;
        let create_index = 8usize;
        let epi_index = 48usize;
        let recv_index = 80usize;
        let send_index = 180usize;
        let create_thread_index = 240usize;
        let start_thread_index = 290usize;
        // 23 words, so it must end clear of `get_thread_pri` at 352.
        let set_event_index = 324usize;
        let get_thread_pri_index = 352usize;
        let set_thread_pri_index = 360usize;
        let sp_task_load_index = 420usize;
        let sp_task_start_go_index = 560usize;
        let sp_task_yield_index = 580usize;
        let sp_task_yielded_index = 600usize;
        let set_timer_index = 650usize;
        let loader_index = 120usize;
        // Room for the 14 resident routines up to `set_timer` (650..725) before
        // `si_device_busy` is appended below.
        let mut words = vec![0u32; 760];
        words[create_index..create_index + 9].copy_from_slice(&[
            0x3c02_8123,
            0x2442_4560,
            0xac82_0000,
            0xac82_0004,
            0xac80_0008,
            0xac80_000c,
            0xac86_0010,
            0x03e0_0008,
            0xac85_0014,
        ]);
        words[epi_index..epi_index + 15].copy_from_slice(&[
            0x3c02_8123,
            0x8c42_4560,
            0x27bd_ffe8,
            0xafb0_0010,
            0x00a0_8021,
            0x1440_0003,
            0xafbf_0014,
            0x0800_1234,
            0x2402_ffff,
            0x14c0_0003,
            0xae04_0014,
            0x0800_1235,
            0x2402_000f,
            0x2402_0010,
            0xa602_0000,
        ]);
        let create = base + create_index as u32 * 4;
        let epi = base + epi_index as u32 * 4;
        let recv = base + recv_index as u32 * 4;
        words[loader_index] = jal(base + loader_index as u32 * 4, create);
        words[loader_index + 20] = jal(base + (loader_index + 20) as u32 * 4, epi);
        words[loader_index + 25] = 0x27a4_0010;
        words[loader_index + 26] = 0x27a5_002c;
        words[loader_index + 27] = jal(base + (loader_index + 27) as u32 * 4, recv);
        words[loader_index + 28] = 0x2406_0001;
        let send = base + send_index as u32 * 4;
        let send_words = &mut words[send_index..send_index + 57];
        send_words[0] = 0x27bd_ffd0;
        send_words[2] = 0x0080_8021;
        send_words[4] = 0x00a0_a821;
        send_words[6] = 0x00c0_9021;
        send_words[10] = jal(send + 40, base + 0x1000);
        send_words[12] = 0x8e03_0008;
        send_words[13] = 0x8e04_0010;
        send_words[14] = 0x0064_182a;
        send_words[34] = 0x8e03_000c;
        send_words[35] = 0x8e04_0008;
        send_words[36] = 0x8e02_0010;
        send_words[37] = 0x0064_1821;
        send_words[38] = 0x0062_001a;
        send_words[48] = 0x0000_1010;
        send_words[49] = 0x8e03_0014;
        send_words[50] = 0x0002_1080;
        send_words[51] = 0x0043_1021;
        send_words[52] = 0xac55_0000;
        send_words[53] = 0x8e02_0008;
        send_words[55] = 0x2442_0001;
        send_words[56] = 0xae02_0008;
        let create_thread = base + create_thread_index as u32 * 4;
        // Use s3 and a different legal store schedule so this fixture proves
        // the role from OSThread initialization rather than one compiler's
        // saved-register choice and instruction positions.
        words[create_thread_index..create_thread_index + 42]
            .copy_from_slice(&create_thread_fixture(create_thread));
        let start_thread = base + start_thread_index as u32 * 4;
        let start_words = &mut words[start_thread_index..start_thread_index + 15];
        start_words[0] = 0x27bd_ffe0;
        start_words[2] = 0x0080_8021;
        start_words[5] = jal(start_thread + 5 * 4, base + 0x1000);
        start_words[7] = 0x9603_0010;
        start_words[9] = 0x2402_0001;
        start_words[10] = 0x1062_0008;
        start_words[11] = 0x2402_0008;
        start_words[12] = 0x1462_001e;
        start_words[13] = 0x2402_0002;
        start_words[14] = 0xa602_0010;
        // The compilation that delegates the `OS_EVENT_PRENMI` handling rather
        // than inlining it: the arguments are captured across the interrupt
        // disable, the selector is scaled by the eight-byte entry stride, and
        // the queue and message are stored through the resulting entry.
        let set_event = base + set_event_index as u32 * 4;
        let event_words = &mut words[set_event_index..set_event_index + 23];
        event_words[0] = 0x27bd_ffe0;
        event_words[1] = 0xafb0_0010;
        event_words[2] = 0x0080_8021;
        event_words[3] = 0xafb1_0014;
        event_words[4] = 0x00a0_8821;
        event_words[5] = 0xafb2_0018;
        event_words[6] = 0xafbf_001c;
        event_words[7] = jal(set_event + 7 * 4, base + 0x1000);
        event_words[8] = 0x00c0_9021;
        event_words[9] = 0x0010_80c0;
        event_words[10] = 0x3c03_8123;
        event_words[11] = 0x2463_df30;
        event_words[12] = 0x0203_8021;
        event_words[13] = 0x0040_2021;
        event_words[14] = 0xae11_0000;
        event_words[15] = jal(set_event + 15 * 4, base + 0x1040);
        event_words[16] = 0xae12_0004;
        event_words[17] = 0x8fbf_001c;
        event_words[18] = 0x8fb2_0018;
        event_words[19] = 0x8fb1_0014;
        event_words[20] = 0x8fb0_0010;
        event_words[21] = 0x03e0_0008;
        event_words[22] = 0x27bd_0020;
        let get_thread_pri = base + get_thread_pri_index as u32 * 4;
        words[get_thread_pri_index..get_thread_pri_index + 6].copy_from_slice(&[
            0x1480_0003,
            0,
            0x3c04_8123,
            0x8c84_4560,
            0x03e0_0008,
            0x8c82_0004,
        ]);
        let set_thread_pri = base + set_thread_pri_index as u32 * 4;
        let pri_words = &mut words[set_thread_pri_index..set_thread_pri_index + 20];
        pri_words[0] = 0x27bd_ffe0;
        pri_words[2] = 0x0080_8021;
        pri_words[4] = 0x00a0_8821;
        pri_words[6] = jal(set_thread_pri + 6 * 4, base + 0x1000);
        pri_words[8] = 0x1600_0003;
        pri_words[9] = 0x0040_9021;
        pri_words[10] = 0x3c10_8123;
        pri_words[11] = 0x8e10_4560;
        pri_words[12] = 0x8e02_0004;
        pri_words[13] = 0x1051_001c;
        pri_words[15] = 0x3c02_8123;
        pri_words[16] = 0x8c42_4560;
        pri_words[17] = 0x1202_000b;
        pri_words[18] = 0xae11_0004;

        let sp_task_load = base + sp_task_load_index as u32 * 4;
        let load_words = &mut words[sp_task_load_index..sp_task_load_index + 131];
        load_words[0] = 0x27bd_ffe0;
        load_words[2] = 0x0080_8021;
        load_words[6] = 0x0220_2821;
        load_words[8] = jal(sp_task_load + 8 * 4, base + 0x1700);
        load_words[9] = 0x2406_0040;
        load_words[68] = 0x3042_0001;
        load_words[69] = 0x1040_0019;
        load_words[79] = 0x8e02_0004;
        load_words[80] = 0x2403_fffe;
        load_words[81] = 0x0043_1024;
        load_words[82] = 0xae02_0004;
        load_words[85] = 0x3042_0004;
        load_words[86] = 0x1040_0008;
        load_words[88] = 0x8e02_0038;
        load_words[94] = 0x0220_2021;
        load_words[95] = jal(sp_task_load + 95 * 4, base + 0x1710);
        load_words[96] = 0x2405_0040;
        load_words[97] = jal(sp_task_load + 97 * 4, base + 0x1800);
        load_words[98] = 0x2404_2b00;
        load_words[100] = 0x3c04_0400;
        load_words[101] = jal(sp_task_load + 101 * 4, base + 0x1810);
        load_words[102] = 0x3484_1000;
        load_words[106] = 0x2404_0001;
        load_words[107] = 0x3c05_0400;
        load_words[108] = 0x34a5_0fc0;
        load_words[110] = jal(sp_task_load + 110 * 4, base + 0x1820);
        load_words[111] = 0x2407_0040;
        load_words[114] = jal(sp_task_load + 114 * 4, base + 0x1830);
        load_words[115] = 0x1440_0001;
        load_words[119] = 0x8e26_0008;
        load_words[120] = 0x8e27_000c;
        load_words[121] = 0x3c05_0400;
        load_words[122] = jal(sp_task_load + 122 * 4, base + 0x1820);
        load_words[123] = 0x34a5_1000;
        load_words[129] = 0x03e0_0008;
        load_words[130] = 0x27bd_0020;

        let sp_task_start_go = base + sp_task_start_go_index as u32 * 4;
        words[sp_task_start_go_index..sp_task_start_go_index + 11].copy_from_slice(&[
            0x27bd_ffe8,
            0xafbf_0010,
            jal(sp_task_start_go + 2 * 4, base + 0x1830),
            0,
            0x1440_fffd,
            0,
            jal(sp_task_start_go + 6 * 4, base + 0x1800),
            0x2404_0125,
            0x8fbf_0010,
            0x03e0_0008,
            0x27bd_0018,
        ]);
        let sp_task_yield = base + sp_task_yield_index as u32 * 4;
        words[sp_task_yield_index..sp_task_yield_index + 7].copy_from_slice(&[
            0x27bd_ffe8,
            0xafbf_0010,
            jal(sp_task_yield + 2 * 4, base + 0x1800),
            0x2404_0400,
            0x8fbf_0010,
            0x03e0_0008,
            0x27bd_0018,
        ]);
        let sp_task_yielded = base + sp_task_yielded_index as u32 * 4;
        words[sp_task_yielded_index..sp_task_yielded_index + 19].copy_from_slice(&[
            0x27bd_ffe8,
            0xafb0_0010,
            0xafbf_0014,
            jal(sp_task_yielded + 3 * 4, base + 0x1840),
            0x0080_8021,
            0x0002_2202,
            0x3042_0080,
            0x1040_0006,
            0x3084_0001,
            0x8e02_0004,
            0x2403_fffd,
            0x0044_1025,
            0x0043_1024,
            0xae02_0004,
            0x0080_1021,
            0x8fbf_0014,
            0x8fb0_0010,
            0x03e0_0008,
            0x27bd_0018,
        ]);
        let set_timer = base + set_timer_index as u32 * 4;
        let timer_words = &mut words[set_timer_index..set_timer_index + 75];
        timer_words[0] = 0x27bd_ffe0;
        timer_words[1] = 0x8fa2_0030;
        timer_words[2] = 0x8fa3_0034;
        timer_words[4] = 0x0080_8021;
        timer_words[8] = 0xae00_0000;
        timer_words[9] = 0xae00_0004;
        timer_words[10] = 0xae06_0010;
        timer_words[11] = 0xae07_0014;
        timer_words[12] = 0xae02_0008;
        timer_words[13] = 0xae03_000c;
        timer_words[14] = 0x8fa4_0038;
        timer_words[15] = 0x8fa5_003c;
        timer_words[17] = 0xae04_0018;
        timer_words[19] = 0xae04_0018;
        timer_words[20] = 0xae02_0010;
        timer_words[21] = 0xae03_0014;
        timer_words[22] = 0xae04_0018;
        timer_words[23] = jal(set_timer + 23 * 4, base + 0x1900);
        timer_words[24] = 0xae05_001c;
        timer_words[30] = jal(set_timer + 30 * 4, base + 0x1910);
        timer_words[58] = jal(set_timer + 58 * 4, base + 0x1920);
        timer_words[59] = 0x0200_2021;
        timer_words[64] = jal(set_timer + 64 * 4, base + 0x1930);
        timer_words[66] = jal(set_timer + 66 * 4, base + 0x1940);
        timer_words[68] = 0x0000_1021;
        timer_words[73] = 0x03e0_0008;
        timer_words[74] = 0x27bd_0020;

        let si_device_busy = base + words.len() as u32 * 4;
        words.extend([
            0x3c02_a480,
            0x3442_0018,
            0x8c42_0000,
            0x3042_0003,
            0x03e0_0008,
            0x0002_102b,
        ]);
        words.extend([0; 5]);
        let discovered = discover_wm_block_runtime_host_bindings(&words, base).unwrap();
        assert_eq!(
            discovered,
            vec![
                HostBinding {
                    symbol: HostBindingSymbol::OsCreateMesgQueue,
                    vram: create,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsCreateThread,
                    vram: create_thread,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsEPiStartDma,
                    vram: epi,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsGetThreadPri,
                    vram: get_thread_pri,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsRecvMesg,
                    vram: recv,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsSendMesg,
                    vram: send,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsSetEventMesg,
                    vram: set_event,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsSiDeviceBusy,
                    vram: si_device_busy,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsSetThreadPri,
                    vram: set_thread_pri,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsSetTimer,
                    vram: set_timer,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsSpTaskLoad,
                    vram: sp_task_load,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsSpTaskStartGo,
                    vram: sp_task_start_go,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsSpTaskYield,
                    vram: sp_task_yield,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsSpTaskYielded,
                    vram: sp_task_yielded,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsStartThread,
                    vram: start_thread,
                },
            ]
        );

        for offset in [
            0usize, 2, 7, 8, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 32,
            34, 35, 38, 40,
        ] {
            let mut broken = words.clone();
            if offset == 38 {
                broken[create_thread_index + offset] = 0;
            } else {
                broken[create_thread_index + offset] ^= 1;
            }
            assert!(
                matches!(
                    discover_overlay_loader_host_bindings(&broken, base),
                    Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                        symbol: HostBindingSymbol::OsCreateThread,
                        candidates,
                    }) if candidates.is_empty()
                ),
                "mutated osCreateThread invariant at word {offset}"
            );
        }

        let mut overwritten_thread_base = words.clone();
        overwritten_thread_base[create_thread_index + 9] = 0x3c13_0000;
        assert!(matches!(
            discover_overlay_loader_host_bindings(&overwritten_thread_base, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsCreateThread,
                candidates,
            }) if candidates.is_empty()
        ));

        let mut duplicate_create_thread = words.clone();
        duplicate_create_thread
            .extend_from_slice(&words[create_thread_index..create_thread_index + 42]);
        assert!(matches!(
            discover_overlay_loader_host_bindings(&duplicate_create_thread, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsCreateThread,
                candidates,
            }) if candidates.len() == 2
        ));
    }

    #[test]
    #[ignore = "needs FN64_DISCOVER_NWXE_ROM"]
    fn nwxe_rsp_task_roles_are_unique_and_invariant_sensitive_when_rom_is_available() {
        let Some(path) = std::env::var_os("FN64_DISCOVER_NWXE_ROM") else {
            eprintln!("skip: FN64_DISCOVER_NWXE_ROM unset");
            return;
        };
        let source = std::fs::read(&path).unwrap_or_else(|error| {
            panic!(
                "reading FN64_DISCOVER_NWXE_ROM {}: {error}",
                path.to_string_lossy()
            )
        });
        let rom = crate::rom::normalize(&source).expect("normalizing NWXE corpus ROM");
        let base = rom.header.entry_point;
        let words = rom.bytes[0x1000..0x101000]
            .chunks_exact(4)
            .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
            .collect::<Vec<_>>();
        let expected = vec![
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskLoad,
                vram: 0x8003_1cc0,
            },
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskStartGo,
                vram: 0x8003_1ecc,
            },
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskYield,
                vram: 0x8003_1f00,
            },
            HostBinding {
                symbol: HostBindingSymbol::OsSpTaskYielded,
                vram: 0x8003_1f20,
            },
        ];
        let load_index = usize::try_from((expected[0].vram - base) / 4).unwrap();
        let load_words = &words[load_index..load_index + 131];
        let load_groups = [
            (
                "copy/yield prefix",
                is_addiu(load_words[0], 29, 29, imm(load_words[0]))
                    && is_move_addu(load_words[2], 16, 4)
                    && is_move_addu(load_words[6], 5, 17)
                    && jal_field(load_words[8]).is_some()
                    && is_addiu(load_words[9], 6, 0, 0x40)
                    && is_andi(load_words[68], 2, 2, 1)
                    && is_beq(load_words[69], 2, 0),
            ),
            (
                "task-header/cache prefix",
                is_lw_at(load_words[79], 2, 16, 4)
                    && is_addiu(load_words[80], 3, 0, -2)
                    && is_sw(load_words[82], 2, 16, 4)
                    && is_andi(load_words[85], 2, 2, 4)
                    && is_beq(load_words[86], 2, 0)
                    && is_lw_at(load_words[88], 2, 16, 0x38)
                    && is_move_addu(load_words[94], 4, 17)
                    && jal_field(load_words[95]).is_some()
                    && is_addiu(load_words[96], 5, 0, 0x40),
            ),
            (
                "status/task DMA",
                jal_field(load_words[97]).is_some()
                    && is_addiu(load_words[98], 4, 0, 0x2b00)
                    && is_lui(load_words[100], 4)
                    && load_words[100] as u16 == 0x0400
                    && jal_field(load_words[101]).is_some()
                    && is_addiu(load_words[106], 4, 0, 1)
                    && is_lui(load_words[107], 5)
                    && load_words[107] as u16 == 0x0400
                    && jal_field(load_words[110]).is_some()
                    && is_addiu(load_words[111], 7, 0, 0x40)
                    && jal_field(load_words[114]).is_some(),
            ),
            (
                "rspboot DMA/epilogue",
                is_lw_at(load_words[119], 6, 17, 8)
                    && is_lw_at(load_words[120], 7, 17, 12)
                    && is_lui(load_words[121], 5)
                    && load_words[121] as u16 == 0x0400
                    && jal_field(load_words[122]) == jal_field(load_words[110])
                    && load_words[123] as u16 == 0x1000
                    && is_jr_ra(load_words[129])
                    && is_addiu(load_words[130], 29, 29, -imm(load_words[0])),
            ),
        ];
        for (group, matched) in load_groups {
            assert!(matched, "NWXE osSpTaskLoad {group} did not match");
        }
        assert!(
            is_sp_task_load(load_words),
            "expected NWXE load body was not structurally recognized"
        );
        assert_eq!(
            discover_rsp_task_host_bindings(&words, base).unwrap(),
            expected
        );
        let expected_timer = HostBinding {
            symbol: HostBindingSymbol::OsSetTimer,
            vram: 0x8003_2600,
        };
        assert_eq!(
            discover_timer_host_bindings(&words, base).unwrap(),
            vec![expected_timer]
        );

        let start_index = usize::try_from((expected[1].vram - base) / 4).unwrap();
        for offset in [68usize, 96, 98, 108, 111, 122, 123] {
            let mut broken = words.clone();
            broken[load_index + offset] ^= 1;
            assert!(matches!(
                discover_rsp_task_host_bindings(&broken, base),
                Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                    symbol: HostBindingSymbol::OsSpTaskLoad,
                    candidates,
                }) if candidates.is_empty()
            ));
        }
        // Word 4 is `bne v0, zero, -3` targeting the `jal __osSpDeviceBusy` at
        // word 2. Both flipping bit 0 (shifting displacement to -4 -> word 1)
        // and flipping bit 16 (`rt`: zero -> at) must invalidate the poll.
        for (offset, mask) in [(2usize, 1u32), (4, 1u32), (4, 1 << 16), (6, 1), (7, 1)] {
            let mut broken = words.clone();
            broken[start_index + offset] ^= mask;
            assert!(
                matches!(
                    discover_rsp_task_host_bindings(&broken, base),
                    Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                        symbol: HostBindingSymbol::OsSpTaskStartGo,
                        candidates,
                    }) if candidates.is_empty()
                ),
                "mutated osSpTaskStartGo invariant at word {offset}"
            );
        }

        let mut duplicate_load = words.clone();
        duplicate_load.extend_from_slice(&words[load_index..load_index + 131]);
        assert!(matches!(
            discover_rsp_task_host_bindings(&duplicate_load, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsSpTaskLoad,
                candidates,
            }) if candidates.len() == 2
        ));

        let mut duplicate_start = words.clone();
        duplicate_start.extend_from_slice(&words[start_index..start_index + 11]);
        assert!(matches!(
            discover_rsp_task_host_bindings(&duplicate_start, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsSpTaskStartGo,
                candidates,
            }) if candidates.len() == 2
        ));

        // Each offset below is one clause of the published contract: the frame
        // and its restore, the stack-passed countdown/queue/message loads, the
        // eight `OSTimer` field writes, and the zero-interval reload. Breaking
        // any one of them must make the routine unrecognizable. Positions that
        // merely implement the list walk are deliberately absent -- they are
        // not part of what `osSetTimer` promises, and a build that delegates
        // the walk must still be recognized.
        let timer_index = usize::try_from((expected_timer.vram - base) / 4).unwrap();
        for offset in [
            0usize, 1, 2, 8, 9, 10, 11, 12, 13, 14, 15, 20, 21, 24, 73, 74,
        ] {
            let mut broken = words.clone();
            broken[timer_index + offset] ^= 1;
            assert!(
                matches!(
                    discover_timer_host_bindings(&broken, base),
                    Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                        symbol: HostBindingSymbol::OsSetTimer,
                        candidates,
                    }) if candidates.is_empty()
                ),
                "mutated osSetTimer invariant at word {offset}"
            );
        }
        let mut duplicate_timer = words.clone();
        duplicate_timer.extend_from_slice(&words[timer_index..timer_index + 100]);
        assert!(matches!(
            discover_timer_host_bindings(&duplicate_timer, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsSetTimer,
                candidates,
            }) if candidates.len() == 2
        ));
    }

    #[test]
    fn running_thread_global_is_triangulated_from_relocated_priority_routines() {
        let resident_vram = 0x8040_0000;
        let running_thread_vram = 0x8040_ff20;
        let mut resident = vec![0u32; 64];
        resident[4..10].copy_from_slice(&[
            0x1480_0003,
            0,
            0x3c04_8041,
            0x8c84_ff20,
            0x03e0_0008,
            0x8c82_0004,
        ]);
        resident[20..40].copy_from_slice(&[
            0x27bd_ffe8,
            0,
            0x0080_8021,
            0,
            0x00a0_8821,
            0,
            0x0c00_1234,
            0,
            0x1600_0002,
            0x0040_9021,
            0x3c10_8041,
            0x8e10_ff20,
            0x8e02_0004,
            0x1051_0002,
            0,
            0x3c02_8042,
            0x8c42_1000,
            0x1202_0002,
            0xae11_0004,
            0,
        ]);

        assert_eq!(
            discover_guest_thread_globals(&resident, resident_vram).unwrap(),
            GuestThreadGlobals {
                running_thread_vram
            }
        );

        resident[31] = 0x8e10_1234;
        assert!(matches!(
            discover_guest_thread_globals(&resident, resident_vram),
            Err(
                HostBindingDiscoveryError::InconsistentRunningThreadGlobals {
                    get_thread_pri: 0x8040_ff20,
                    set_thread_pri: 0x8041_1234,
                }
            )
        ));
    }

mod running_thread_global {
    use super::*;
    use crate::host_bindings::thread::is_get_thread_pri;

    const BASE: u32 = 0x8010_4000;
    const CURRENT: u32 = 0x8034_8040;
    const GET: [u32; 6] = [
        0x1480_0003,
        0,
        0x3c04_8035,
        0x8c84_8040,
        0x03e0_0008,
        0x8c82_0004,
    ];
    const SET: [u32; 20] = [
        0x27bd_ffd8,
        0xafbf_0024,
        0x0080_9821,
        0x00a0_a021, // s3 = t, s4 = pri
        0x0c04_1800,
        0,
        0x1660_0003,
        0x0040_9021, // bnez s3, queue
        0x3c08_8035,
        0x8d13_8040, // null path: s3 = *current
        0x3c0a_8022,
        0x8d4a_1040, // queue in the old extraction slots
        0x8e69_0004,
        0x1134_000c,
        0,
        0xae74_0004, // compare and update t->priority
        0,
        0,
        0,
        0,
    ];

    fn discover(set: &[u32]) -> Result<GuestThreadGlobals, HostBindingDiscoveryError> {
        let words = [&GET[..], set].concat();
        let probe = probe_wm_block_runtime_host_bindings(&words, BASE);
        for (symbol, vram) in [
            (HostBindingSymbol::OsGetThreadPri, BASE),
            (HostBindingSymbol::OsSetThreadPri, BASE + 24),
        ] {
            assert!(probe.contains(&(symbol, HostBindingProbeOutcome::Resolved { vram })));
        }
        discover_guest_thread_globals(&words, BASE)
    }

    #[test]
    fn recognizes_get_thread_pri_with_an_unfilled_return_delay_slot() {
        let get = [GET[0], GET[1], GET[2], GET[3], 0x8c82_0004, 0x03e0_0008, 0];
        let resolved = (
            HostBindingSymbol::OsGetThreadPri,
            HostBindingProbeOutcome::Resolved { vram: BASE },
        );
        let words = [&get[..], &SET[..]].concat();
        assert!(probe_wm_block_runtime_host_bindings(&words, BASE).contains(&resolved));
        assert_eq!(
            discover_guest_thread_globals(&words, BASE),
            Ok(GuestThreadGlobals {
                running_thread_vram: CURRENT
            })
        );

        // A delay slot that changes the returned value is a different routine.
        let mut busy_slot = get;
        busy_slot[6] = 0x2442_0001; // addiu v0, v0, 1
        let words = [&busy_slot[..], &SET[..]].concat();
        assert!(!probe_wm_block_runtime_host_bindings(&words, BASE).contains(&resolved));
    }

    #[test]
    fn get_thread_pri_rejects_short_tails_and_other_branch_targets() {
        // End-clamped windows can hand the predicate a tail shorter than the
        // routine.
        for len in 0..GET.len() {
            assert!(!is_get_thread_pri(&GET[..len]), "{len}-word tail");
            let image = [&SET[..], &GET[..len]].concat();
            assert!(discover_guest_thread_globals(&image, BASE).is_err());
        }
        // `bnez a0` past the routine, then an unrelated `return -1` leaf.
        let elsewhere = [
            0x1480_0006,
            0,
            GET[2],
            GET[3],
            0x8c82_0004,
            0x03e0_0008,
            0,
        ];
        assert!(!is_get_thread_pri(&elsewhere));
        let mut filled = GET;
        filled[0] = 0x1480_0004;
        assert!(!is_get_thread_pri(&filled));
        assert!(is_get_thread_pri(&GET));
    }

    #[test]
    fn follows_scheduled_null_load_past_decoy_queue() {
        for shift in 0..=4 {
            let mut set = SET;
            set[6..].rotate_right(shift);
            assert_eq!(
                discover(&set),
                Ok(GuestThreadGlobals {
                    running_thread_vram: CURRENT
                }),
                "shift {shift}"
            );
        }
    }

    #[test]
    fn unrelated_immediates_cannot_fake_agreement() {
        let mut set = SET;
        set[9] = 0x8d13_8100;
        set[10..12].copy_from_slice(&[0x340a_8035, 0x340b_8040]);
        assert_eq!(
            discover(&set),
            Err(
                HostBindingDiscoveryError::InconsistentRunningThreadGlobals {
                    get_thread_pri: CURRENT,
                    set_thread_pri: 0x8034_8100,
                }
            )
        );
    }

    #[test]
    fn follows_spilled_argument_through_the_join() {
        let mut set = SET;
        set[2] = 0xafa4_0028; // save t
        set[5] = 0x8fb3_0028; // reload in the call delay slot
        set[6] = 0x1660_0004;
        set[9..12].copy_from_slice(&[0x8d0b_8040, 0xafab_0028, 0x8fb3_0028]);
        assert_eq!(discover(&set).unwrap().running_thread_vram, CURRENT);
    }

    #[test]
    fn tracks_a_split_address_and_invalidates_a_clobbered_upper_half() {
        let mut set = SET;
        set[7..9].swap(0, 1); // materialize the high half in the branch delay slot
        assert_eq!(discover(&set).unwrap().running_thread_vram, CURRENT);
        set[8] = 0x2408_0000;
        assert!(discover(&set).is_err());
    }

    #[test]
    fn competing_replacements_of_thread_aliases_are_ambiguous() {
        let mut set = SET;
        set[5] = 0x0080_a821; // s5 also holds t
        set[6] = 0x1660_0005;
        set[11] = 0x8d55_1040; // second global overwrites s5 on the null path
        assert!(matches!(
            discover(&set),
            Err(HostBindingDiscoveryError::ProbeFailed {
                symbol: HostBindingSymbol::OsSetThreadPri,
                ..
            })
        ));
    }

    #[test]
    fn rejects_detached_null_load_even_when_queue_agrees() {
        for (index, replacement) in [
            (2, 0x00c0_9821),  // tested value came from a2
            (6, 0x1680_0003),  // tested priority
            (6, 0x1660_0001),  // no null-only instructions
            (6, 0x1660_000c),  // non-null path skips the entire update
            (8, 0x3408_8035),  // unrelated immediate instead of lui
            (9, 0x8d0b_8040),  // load into unrelated t3
            (12, 0x8d49_0004), // read queue priority
            (14, 0x0140_9821), // overwrite t after the comparison
            (15, 0xad54_0004), // write queue priority
        ] {
            let mut set = SET;
            set[10..12].copy_from_slice(&[0x3c0a_8035, 0x8d4a_8040]);
            set[index] = replacement;
            assert!(discover(&set).is_err(), "word {index}");
        }
    }

    #[test]
    fn requires_one_complete_match_of_each_routine() {
        use HostBindingSymbol::{OsGetThreadPri, OsSetThreadPri};
        for (words, symbol, candidates) in [
            (SET.to_vec(), OsGetThreadPri, vec![]),
            (GET.to_vec(), OsSetThreadPri, vec![]),
            ([&GET[..], &SET[..19]].concat(), OsSetThreadPri, vec![]),
            (
                [&GET[..], &GET, &SET].concat(),
                OsGetThreadPri,
                vec![BASE, BASE + 24],
            ),
            (
                [&GET[..], &SET, &SET].concat(),
                OsSetThreadPri,
                vec![BASE + 24, BASE + 104],
            ),
        ] {
            assert_eq!(
                discover_guest_thread_globals(&words, BASE),
                Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { symbol, candidates })
            );
        }
    }
}

mod overlapping_run_collapse {
    use super::*;

    #[test]
    fn one_routine_matching_at_adjacent_starts_is_one_candidate() {
        // A window wider than the routine also matches when it merely contains
        // it, so the same routine matches at several adjacent start offsets.
        let run = [0x8000_1000, 0x8000_1004, 0x8000_1008, 0x8000_100c];
        assert_eq!(collapse_overlapping_runs(&run), vec![0x8000_100c]);
    }

    #[test]
    fn the_reported_address_is_the_routine_entry_not_the_padding_before_it() {
        // Callers resolve `jal` targets against this address, so a run must
        // report its latest start -- the routine's own entry -- rather than an
        // earlier start that matched only by including preceding filler.
        let run = [0x8000_2000, 0x8000_2004];
        assert_eq!(collapse_overlapping_runs(&run), vec![0x8000_2004]);
    }

    #[test]
    fn genuinely_distinct_routines_stay_separate_candidates() {
        // Two real routines are never adjacent at word granularity, so
        // collapsing cannot hide real ambiguity.
        let distinct = [0x8000_1000, 0x8000_1004, 0x8000_3000];
        assert_eq!(
            collapse_overlapping_runs(&distinct),
            vec![0x8000_1004, 0x8000_3000]
        );
    }

    #[test]
    fn an_empty_candidate_list_stays_empty() {
        assert!(collapse_overlapping_runs(&[]).is_empty());
    }
}

mod create_mesg_queue_is_register_allocation_free {
    use super::*;

    /// The documented six-word queue init, with the sentinel materialized once
    /// into `$v0` -- the 1998-era build's allocation.
    fn single_register_form() -> Vec<u32> {
        vec![
            0x3c02_8005, // lui   $v0, 0x8005
            0x2442_8860, // addiu $v0, $v0, -0x77a0
            0xac82_0000, // sw    $v0, 0($a0)     mtqueue
            0xac82_0004, // sw    $v0, 4($a0)     fullqueue
            0xac80_0008, // sw    $zero, 8($a0)   validCount
            0xac80_000c, // sw    $zero, 12($a0)  first
            0xac86_0010, // sw    $a2, 16($a0)    msgCount
            0x03e0_0008, // jr    $ra
            0xac85_0014, // sw    $a1, 20($a0)    msg
            0, 0, 0,
        ]
    }

    /// The same behavior with the sentinel materialized into two registers,
    /// which is what the 1996-era build emits. Same ABI, different allocation.
    fn two_register_form() -> Vec<u32> {
        vec![
            0x3c0e_8003, // lui   $t6, 0x8003
            0x3c0f_8003, // lui   $t7, 0x8003
            0x25ce_3af0, // addiu $t6, $t6, 0x3af0
            0x25ef_3af0, // addiu $t7, $t7, 0x3af0
            0xac8e_0000, // sw    $t6, 0($a0)
            0xac8f_0004, // sw    $t7, 4($a0)
            0xac80_0008, // sw    $zero, 8($a0)
            0xac80_000c, // sw    $zero, 12($a0)
            0xac86_0010, // sw    $a2, 16($a0)
            0x03e0_0008, // jr    $ra
            0xac85_0014, // sw    $a1, 20($a0)
            0,
        ]
    }

    #[test]
    fn both_compilations_of_the_same_routine_are_recognized() {
        assert!(is_create_mesg_queue(&single_register_form()));
        assert!(is_create_mesg_queue(&two_register_form()));
    }

    #[test]
    fn queue_heads_taking_different_sentinels_are_rejected() {
        // Requiring both heads to receive the SAME computed address is what
        // keeps this a queue-initializer predicate rather than "any six
        // stores through $a0".
        let mut words = two_register_form();
        words[1] = 0x3c0f_8004; // $t7 now denotes a different address
        assert!(!is_create_mesg_queue(&words));
    }

    #[test]
    fn a_missing_documented_field_is_rejected() {
        let mut words = single_register_form();
        words[6] = 0x0000_0000; // drop the msgCount store
        assert!(!is_create_mesg_queue(&words));
    }

    #[test]
    fn storing_the_wrong_argument_to_a_field_is_rejected() {
        let mut words = single_register_form();
        words[8] = 0xac86_0014; // msg <- $a2 instead of the o32 second argument
        assert!(!is_create_mesg_queue(&words));
    }
}

/// The per-symbol probe is a measurement surface over the same recognizers the
/// production chain uses. If the two ever disagree the probe is reporting
/// fiction, so the agreement is pinned rather than assumed.
mod per_symbol_probe_agrees_with_the_chain {
    use super::*;

    /// A synthetic image the chain resolves completely would be large; instead
    /// assert the structural invariants that make the probe's numbers legible.
    #[test]
    fn the_probe_reports_every_symbol_exactly_once() {
        let words = vec![0u32; 512];
        let outcomes = probe_wm_block_runtime_host_bindings(&words, 0x8000_0400);
        assert_eq!(outcomes.len(), WM_BLOCK_RUNTIME_HOST_SYMBOLS.len());
        for symbol in WM_BLOCK_RUNTIME_HOST_SYMBOLS {
            assert_eq!(
                outcomes
                    .iter()
                    .filter(|(candidate, _)| *candidate == symbol)
                    .count(),
                1,
                "{symbol:?} must appear exactly once"
            );
        }
    }

    /// Zeroed words match nothing, so every standalone role is Absent and the
    /// two derived roles are NotReached. Absent and NotReached must never
    /// collapse into one another -- that conflation is the whole reason this
    /// probe exists.
    #[test]
    fn derived_roles_are_not_reached_rather_than_absent() {
        let words = vec![0u32; 512];
        let outcomes = probe_wm_block_runtime_host_bindings(&words, 0x8000_0400);
        let outcome = |symbol: HostBindingSymbol| {
            outcomes
                .iter()
                .find(|(candidate, _)| *candidate == symbol)
                .map(|(_, outcome)| outcome.clone())
                .expect("every symbol is reported")
        };
        for symbol in [
            HostBindingSymbol::OsSpTaskStartGo,
            HostBindingSymbol::OsSpTaskYield,
        ] {
            assert!(
                matches!(outcome(symbol), HostBindingProbeOutcome::NotReached { .. }),
                "{symbol:?} is only reachable through an earlier stage"
            );
        }
        for symbol in [
            HostBindingSymbol::OsCreateMesgQueue,
            HostBindingSymbol::OsEPiStartDma,
            HostBindingSymbol::OsRecvMesg,
            HostBindingSymbol::OsSetTimer,
            HostBindingSymbol::OsSiDeviceBusy,
            HostBindingSymbol::OsSpTaskLoad,
        ] {
            assert_eq!(
                outcome(symbol),
                HostBindingProbeOutcome::Absent,
                "{symbol:?} was evaluated and found nothing"
            );
        }
    }

    /// NotReached is neither resolved nor evaluated. Scoring it as either
    /// would produce exactly the misleading denominator this probe replaces.
    #[test]
    fn not_reached_is_scored_as_neither_resolved_nor_evaluated() {
        let not_reached = HostBindingProbeOutcome::NotReached { needs: "whatever" };
        assert!(!not_reached.is_resolved());
        assert!(!not_reached.was_evaluated());
        let absent = HostBindingProbeOutcome::Absent;
        assert!(!absent.is_resolved());
        assert!(absent.was_evaluated());
        let resolved = HostBindingProbeOutcome::Resolved { vram: 0x8000_0400 };
        assert!(resolved.is_resolved());
        assert!(resolved.was_evaluated());
    }

    /// The optional programmed-IO roles: `osEPiWriteIo` and `osEPiReadIo`.
    ///
    /// Fixtures are built from the public routine's shape rather than copied
    /// from any ROM, so a clause that stops being load-bearing shows up here as
    /// a test that still passes after the mutation it is supposed to catch.
    mod programmed_io {
        use super::*;

        const BASE: u32 = 0x8000_1000;
        const ACQUIRE: u32 = BASE + 0x400;
        const RELEASE: u32 = BASE + 0x480;
        const RAW_WRITE: u32 = BASE + 0x500;
        const RAW_READ: u32 = BASE + 0x600;

        fn jal_to(target: u32) -> u32 {
            0x0c00_0000 | (target >> 2 & 0x03ff_ffff)
        }

        /// The public wrapper: frame, save `$ra`, preserve the three o32
        /// arguments, then acquire / raw op / release, then tear the frame down.
        fn wrapper(raw: u32) -> Vec<u32> {
            vec![
                0x27bd_ffe0,      // addiu $sp, $sp, -32
                0xafb0_0010,      // sw    $s0, 16($sp)
                0x0080_8021,      // move  $s0, $a0
                0xafb1_0014,      // sw    $s1, 20($sp)
                0x00a0_8821,      // move  $s1, $a1
                0xafb2_0018,      // sw    $s2, 24($sp)
                0xafbf_001c,      // sw    $ra, 28($sp)
                jal_to(ACQUIRE),  // jal   __osPiGetAccess
                0x00c0_9021,      // move  $s2, $a2   (delay slot)
                0x0200_2021,      // move  $a0, $s0
                0x0220_2821,      // move  $a1, $s1
                jal_to(raw),      // jal   __osEPiRaw{Read,Write}Io
                0x0240_3021,      // move  $a2, $s2   (delay slot)
                jal_to(RELEASE),  // jal   __osPiRelAccess
                0x0040_8021,      // move  $s0, $v0   (delay slot)
                0x0200_1021,      // move  $v0, $s0
                0x8fbf_001c,      // lw    $ra, 28($sp)
                0x8fb2_0018,      // lw    $s2, 24($sp)
                0x8fb1_0014,      // lw    $s1, 20($sp)
                0x8fb0_0010,      // lw    $s0, 16($sp)
                0x03e0_0008,      // jr    $ra
                0x27bd_0020,      // addiu $sp, $sp, 32
            ]
        }

        /// The raw device routine: poll PI status, publish the handle's bus
        /// timing, then form the uncached device pointer from `handle + 12` and
        /// perform exactly one access through it.
        fn raw_device_io(store: bool) -> Vec<u32> {
            let mut words = vec![
                0x3c02_a460, // lui   $v0, 0xa460
                0x3442_0010, // ori   $v0, $v0, 0x10   (PI_STATUS_REG)
                0x8c42_0000, // lw    $v0, 0($v0)
                0x3042_0003, // andi  $v0, $v0, 3
                0x1440_fffd, // bnez  $v0, poll
                0x0000_0000, // nop
                0x8c82_000c, // lw    $v0, 12($a0)     handle->baseAddress
                0x3c03_a000, // lui   $v1, 0xa000      uncached KSEG1
                0x0045_1025, // or    $v0, $v0, $a1    | devAddr
                0x0043_1025, // or    $v0, $v0, $v1
            ];
            words.push(if store {
                0xac46_0000 // sw $a2, 0($v0)
            } else {
                0x8c42_0000 // lw $v0, 0($v0)
            });
            words.push(0x03e0_0008); // jr $ra
            words.push(0x0000_1021); // move $v0, $zero
            words
        }

        /// Lay the two wrappers and their callees into one image so discovery
        /// runs over the same word array a real scan would see.
        fn image() -> Vec<u32> {
            let mut words = vec![0u32; 0x400];
            let place = |words: &mut Vec<u32>, vram: u32, body: &[u32]| {
                let index = ((vram - BASE) / 4) as usize;
                if words.len() < index + body.len() {
                    words.resize(index + body.len(), 0);
                }
                words[index..index + body.len()].copy_from_slice(body);
            };
            place(&mut words, BASE + 0x100, &wrapper(RAW_WRITE));
            place(&mut words, BASE + 0x200, &wrapper(RAW_READ));
            place(&mut words, RAW_WRITE, &raw_device_io(true));
            place(&mut words, RAW_READ, &raw_device_io(false));
            words
        }

        #[test]
        fn both_programmed_io_roles_resolve_and_are_told_apart_by_direction() {
            let bindings = discover_programmed_io_host_bindings(&image(), BASE);
            assert_eq!(
                bindings,
                vec![
                    HostBinding {
                        symbol: HostBindingSymbol::OsEPiWriteIo,
                        vram: BASE + 0x100,
                    },
                    HostBinding {
                        symbol: HostBindingSymbol::OsEPiReadIo,
                        vram: BASE + 0x200,
                    },
                ],
                "the two halves differ only in the direction of the single \
                 device access their raw routine performs"
            );
        }

        /// An SRAM title links neither routine. That is not an error, which is
        /// the whole reason these roles are discovered separately from the
        /// gated fifteen.
        #[test]
        fn a_title_without_the_routines_yields_no_bindings_rather_than_failing() {
            let words = vec![0u32; 0x400];
            assert!(discover_programmed_io_host_bindings(&words, BASE).is_empty());
        }

        /// The clause that rejects the generic three-argument forwarding
        /// wrapper: `__osPiGetAccess(void)` takes no arguments, so a routine
        /// that establishes its first callee's arguments is something else.
        #[test]
        fn an_argument_taking_first_call_is_not_the_public_wrapper() {
            let mut words = image();
            let index = ((BASE + 0x100 - BASE) / 4) as usize;
            // Establish $a0 for the acquire call.
            words[index + 6] = 0x2404_0001; // addiu $a0, $zero, 1
            let bindings = discover_programmed_io_host_bindings(&words, BASE);
            assert!(
                !bindings
                    .iter()
                    .any(|binding| binding.symbol == HostBindingSymbol::OsEPiWriteIo),
                "a wrapper whose first call takes arguments is not osEPiWriteIo"
            );
        }

        /// The callee check. A same-shaped wrapper that forwards to something
        /// which never forms an uncached device pointer out of `handle + 12` is
        /// not programmed IO, and is what produced the corpus false positives.
        #[test]
        fn a_callee_that_is_not_pi_device_io_is_rejected() {
            let mut words = image();
            let index = ((RAW_WRITE - BASE) / 4) as usize;
            // Load some other field instead of the handle's baseAddress.
            words[index + 6] = 0x8c82_0020; // lw $v0, 32($a0)
            let bindings = discover_programmed_io_host_bindings(&words, BASE);
            assert!(
                !bindings
                    .iter()
                    .any(|binding| binding.symbol == HostBindingSymbol::OsEPiWriteIo),
                "the callee must read the documented OSPiHandle baseAddress"
            );
        }

        /// Acquire and release are distinct routines. A wrapper that calls the
        /// same target twice is not the bus-bracketed shape.
        #[test]
        fn identical_bracket_targets_are_not_a_mutex_pair() {
            let mut words = image();
            let index = ((BASE + 0x100 - BASE) / 4) as usize;
            words[index + 13] = jal_to(ACQUIRE);
            let bindings = discover_programmed_io_host_bindings(&words, BASE);
            assert!(!bindings
                .iter()
                .any(|binding| binding.symbol == HostBindingSymbol::OsEPiWriteIo));
        }

        /// Ambiguity is dropped, never guessed: binding the wrong address would
        /// redirect a guest call into an unrelated host shim.
        #[test]
        fn a_duplicated_role_is_omitted_rather_than_chosen_arbitrarily() {
            let mut words = image();
            let source = ((BASE + 0x100 - BASE) / 4) as usize;
            let body = words[source..source + 22].to_vec();
            let clone_at = ((BASE + 0x300 - BASE) / 4) as usize;
            words[clone_at..clone_at + body.len()].copy_from_slice(&body);
            let bindings = discover_programmed_io_host_bindings(&words, BASE);
            assert!(
                !bindings
                    .iter()
                    .any(|binding| binding.symbol == HostBindingSymbol::OsEPiWriteIo),
                "two candidate addresses must drop the role, not pick one"
            );
        }

        /// These roles must stay out of the gated catalog, or the three titles
        /// that resolve 15/15 today would start failing discovery.
        #[test]
        fn programmed_io_roles_are_not_part_of_the_gated_catalog() {
            for symbol in PROGRAMMED_IO_HOST_SYMBOLS {
                assert!(
                    !WM_BLOCK_RUNTIME_HOST_SYMBOLS.contains(&symbol),
                    "{symbol:?} must remain optional"
                );
            }
            assert_eq!(WM_BLOCK_RUNTIME_HOST_SYMBOLS.len(), 15);
        }
    }

    /// The FlashRAM API roles.
    ///
    /// Binding these keeps the guest's flash driver from running at all, so
    /// nothing has to decode the command register. Fixtures are synthesised
    /// from the published protocol rather than copied from a ROM.
    mod flash {
        use super::*;

        const BASE: u32 = 0x8000_2000;
        const EPI_WRITE: u32 = BASE + 0x800;
        const EPI_READ: u32 = BASE + 0x900;

        fn jal_to(target: u32) -> u32 {
            0x0c00_0000 | (target >> 2 & 0x03ff_ffff)
        }

        fn lui(register: u32, immediate: u16) -> u32 {
            0x3c00_0000 | (register << 16) | u32::from(immediate)
        }

        fn li(register: u32, value: u16) -> u32 {
            0x2400_0000 | (register << 16) | u32::from(value)
        }

        /// Select the sector with 0x4B, launch with 0x78, poll until ready.
        fn sector_erase() -> Vec<u32> {
            vec![
                0x27bd_ff88,             // addiu $sp, $sp, -120
                lui(2, 0x4b00),          // the sector-select command
                0x0082_3025,             // or    $a2, $a0, $v0
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                lui(6, 0x7800),          // the erase command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                jal_to(EPI_READ),        // jal   osEPiReadIo  (status)
                0x27a6_005c,
                0x8fa2_005c,             // lw    $v0, 0x5c($sp)
                0x3042_0002,             // andi  $v0, $v0, 2   (busy bit)
                0x1440_fff9,             // bnez  $v0, poll     (backward)
                0x0000_0000,
                0x03e0_0008,             // jr    $ra
                0x27bd_0078,
            ]
        }

        /// Enter read-array mode with 0xF0, then loop pages.
        fn read_array() -> Vec<u32> {
            vec![
                0x27bd_ffc8,             // addiu $sp, $sp, -56
                0x8fb4_0048,             // lw    $s4, 0x48($sp)  o32 arg 5
                0x8fb6_004c,             // lw    $s6, 0x4c($sp)  o32 arg 6
                lui(6, 0xf000),          // read-array mode
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0045_2825,
                jal_to(EPI_READ),        // jal   osEPiReadIo
                0x27a6_0010,
                0x2e82_0101,             // page loop test
                0x1040_fffa,             // beqz  ..., loop      (backward)
                0x0000_0000,
                0x03e0_0008,             // jr    $ra
                0x27bd_0038,
            ]
        }

        /// Build the published handle: type 8, latency 5, pageSize 0x0F,
        /// relDuration 2, pulse 0x0C, domain 1, base 0xA800_0000.
        fn flash_init() -> Vec<u32> {
            vec![
                0x27bd_ffe0,             // addiu $sp, $sp, -32
                0xafbf_001c,             // sw    $ra, 28($sp)
                lui(3, 0xa800),          // the published device base
                0x1043_0030,             // beq   $v0, $v1, done  (idempotent)
                li(2, 8),                // deviceType
                0xa022_844c,             // sb    $v0, ...
                li(2, 5),                // latency
                0xa022_844d,             // sb
                li(2, 0x0c),             // pulse
                0xa022_8450,             // sb
                li(2, 0x0f),             // pageSize
                0xa022_844e,             // sb
                li(2, 2),                // relDuration
                0xa022_844f,             // sb
                li(2, 1),                // domain
                0xa022_8451,             // sb
                0x03e0_0008,             // jr    $ra
                0x27bd_0020,
            ]
        }

        /// Enter Silicon ID mode with 0xE1, then DMA-read the 8-byte ID.
        fn read_id() -> Vec<u32> {
            let helper = BASE + 0x980;
            vec![
                0x27bd_ffc8,             // addiu $sp, $sp, -56
                jal_to(helper),          // status check
                0x0000_0000,
                lui(6, 0xe100),          // Silicon ID command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                li(2, 8),                // 8-byte ID transfer
                jal_to(helper),          // osInvalDCache
                0x0000_0000,
                jal_to(helper),          // osEPiStartDma
                0x0000_0000,
                jal_to(helper),          // osRecvMesg
                0x0000_0000,
                0x03e0_0008,             // jr    $ra
                0x27bd_0038,
            ]
        }

        /// Select status mode with 0xD2, read back, and store the status byte.
        fn read_status() -> Vec<u32> {
            vec![
                0x27bd_ffd8,             // addiu $sp, $sp, -40
                lui(6, 0xd200),          // status mode command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                jal_to(EPI_READ),        // jal   osEPiReadIo
                0x27a6_0010,
                lui(6, 0xd200),
                jal_to(EPI_WRITE),
                0x0000_0000,
                jal_to(EPI_READ),
                0x27a6_0010,
                0x8fa2_0010,             // lw    $v0, 0x10($sp)
                0xa242_0000,             // sb    $v0, 0($s2)
                0x03e0_0008,             // jr    $ra
                0x27bd_0028,
            ]
        }

        /// Select status mode with 0xD2, then write zero through osEPiWriteIo.
        fn clear_status() -> Vec<u32> {
            vec![
                0x27bd_ffe8,             // addiu $sp, $sp, -24
                lui(6, 0xd200),          // status mode command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                jal_to(EPI_WRITE),       // clear status (0)
                0x0000_3021,             // move  $a2, $zero
                0x03e0_0008,             // jr    $ra
                0x27bd_0018,
            ]
        }

        /// Chip-wide erase: 0x3C then 0x78, then poll status until ready.
        fn all_erase() -> Vec<u32> {
            vec![
                0x27bd_ff88,             // addiu $sp, $sp, -120
                lui(6, 0x3c00),          // all-erase command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                lui(6, 0x7800),          // erase execute command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                jal_to(EPI_READ),        // jal   osEPiReadIo  (status)
                0x27a6_005c,
                0x8fa2_005c,             // lw    $v0, 0x5c($sp)
                0x3042_0002,             // andi  $v0, $v0, 2   (busy bit)
                0x1440_fff9,             // bnez  $v0, poll     (backward)
                0x0000_0000,
                0x03e0_0008,             // jr    $ra
                0x27bd_0078,
            ]
        }

        /// Non-blocking chip-wide erase (`osFlashAllEraseThrough`): issues
        /// 0x3C + 0x78 without polling `osEPiReadIo`.
        fn all_erase_through() -> Vec<u32> {
            vec![
                0x27bd_ffe8,             // addiu $sp, $sp, -24
                lui(6, 0x3c00),          // all-erase command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                lui(6, 0x7800),          // erase execute command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                0x03e0_0008,             // jr    $ra
                0x27bd_0018,
            ]
        }

        /// Stage one 128-byte page with command 0xB4 and PI DMA.
        fn write_buffer() -> Vec<u32> {
            let dma = BASE + 0x9c0;
            vec![
                0x27bd_ffd8,             // addiu $sp, $sp, -40
                lui(6, 0xb400),          // write-buffer command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                li(2, 0x80),             // 128-byte Flash page size
                jal_to(dma),             // jal   osEPiStartDma
                0x0000_0000,
                0x03e0_0008,             // jr    $ra
                0x27bd_0028,
            ]
        }

        /// Program staged page with 0xA5 (optionally preceded by 0xB4 and
        /// compiler-hoisted version load before `addiu $sp, $sp, -N`).
        fn write_array(include_b4: bool, hoisted_prologue: bool) -> Vec<u32> {
            let mut body = Vec::new();
            if hoisted_prologue {
                body.push(lui(3, 0x8009));       // lui   $v1, %hi(__osFlashVersion)
                body.push(0x8c63_0b90);          // lw    $v1, %lo(__osFlashVersion)($v1)
            }
            body.push(0x27bd_ff90);              // addiu $sp, $sp, -112
            if include_b4 {
                body.push(lui(6, 0xb400));       // old-flash buffer command
                body.push(jal_to(EPI_WRITE));
                body.push(0x0000_0000);
            }
            body.extend([
                lui(6, 0xa500),          // program-page command
                jal_to(EPI_WRITE),       // jal   osEPiWriteIo
                0x0000_0000,
                jal_to(EPI_READ),        // jal   osEPiReadIo  (status)
                0x27a6_005c,
                0x8fa2_005c,             // lw    $v0, 0x5c($sp)
                0x3042_0001,             // andi  $v0, $v0, 1   (program busy)
                0x1440_fff9,             // bnez  $v0, poll     (backward)
                0x0000_0000,
                0x03e0_0008,             // jr    $ra
                0x27bd_0070,
            ]);
            body
        }

        fn image() -> Vec<u32> {
            let mut words = vec![0u32; 0x800];
            let mut place = |vram: u32, body: &[u32]| {
                let index = ((vram - BASE) / 4) as usize;
                words[index..index + body.len()].copy_from_slice(body);
            };
            place(BASE + 0x100, &flash_init());
            place(BASE + 0x200, &sector_erase());
            place(BASE + 0x300, &read_array());
            place(BASE + 0x400, &read_id());
            place(BASE + 0x500, &read_status());
            place(BASE + 0x600, &clear_status());
            place(BASE + 0x700, &all_erase());
            place(BASE + 0x800, &write_buffer());
            place(BASE + 0x900, &write_array(true, true));
            words
        }

        fn anchors() -> Vec<HostBinding> {
            vec![
                HostBinding {
                    symbol: HostBindingSymbol::OsEPiWriteIo,
                    vram: EPI_WRITE,
                },
                HostBinding {
                    symbol: HostBindingSymbol::OsEPiReadIo,
                    vram: EPI_READ,
                },
            ]
        }

        #[test]
        fn all_nine_flash_roles_resolve_at_their_own_addresses() {
            let found = discover_flash_host_bindings(&image(), BASE, &anchors());
            let mut rendered = found
                .iter()
                .map(|binding| (binding.symbol, binding.vram))
                .collect::<Vec<_>>();
            rendered.sort_by_key(|entry| entry.1);
            assert_eq!(
                rendered,
                vec![
                    (HostBindingSymbol::OsFlashInit, BASE + 0x100),
                    (HostBindingSymbol::OsFlashSectorErase, BASE + 0x200),
                    (HostBindingSymbol::OsFlashReadArray, BASE + 0x300),
                    (HostBindingSymbol::OsFlashReadId, BASE + 0x400),
                    (HostBindingSymbol::OsFlashReadStatus, BASE + 0x500),
                    (HostBindingSymbol::OsFlashClearStatus, BASE + 0x600),
                    (HostBindingSymbol::OsFlashAllErase, BASE + 0x700),
                    (HostBindingSymbol::OsFlashWriteBuffer, BASE + 0x800),
                    (HostBindingSymbol::OsFlashWriteArray, BASE + 0x900),
                ]
            );
        }

        #[test]
        fn extract_flash_handle_vram_recovers_ido_and_gcc_layouts_and_rejects_conflicts() {
            // IDO-style: lui $at, 0x800a; sb $v0, -0x7bb4($at) -> base = 0x8009_8448.
            let ido_body = vec![
                0x27bd_ffe0, // addiu $sp, $sp, -32
                0xafbf_001c, // sw    $ra, 28($sp)
                lui(1, 0x800a),
                lui(3, 0xa800),
                0x1043_0010, // beq   $v0, $v1, done
                li(2, 8),
                0xa022_844c, // sb $v0, -0x7bb4($at) -> 0x8009_8448 + 4
                li(2, 5),
                0xa022_844d, // + 5
                li(2, 0x0f),
                0xa022_844e, // + 6
                li(2, 2),
                0xa022_844f, // + 7
                li(2, 0x0c),
                0xa022_8450, // + 8
                li(2, 1),
                0xa022_8451, // + 9
                0xac23_8454, // sw $v1, -0x7bac($at) -> + 12 (0xa800_0000)
                0x03e0_0008, // jr $ra
                0x2422_8448, // addiu $v0, $at, -0x7bb8 -> 0x8009_8448
            ];
            assert_eq!(
                extract_flash_handle_vram(&ido_body, BASE, BASE),
                Some(0x8009_8448)
            );

            // GCC-style: materialize handle pointer in $t0, store fields, move $v0, $t0.
            let gcc_body = vec![
                0x27bd_ffe0,
                lui(8, 0x8012),
                0x2508_3400, // addiu $t0, $t0, 0x3400 -> 0x8012_3400
                lui(9, 0xa800),
                0x1049_0010,
                li(10, 8),
                0xa10a_0004, // sb $t2, 4($t0)
                li(10, 5),
                0xa10a_0005, // sb $t2, 5($t0)
                li(10, 0x0f),
                0xa10a_0006, // sb $t2, 6($t0)
                li(10, 2),
                0xa10a_0007, // sb $t2, 7($t0)
                0xad09_000c, // sw $t1, 12($t0)
                0x03e0_0008, // jr $ra
                0x0100_1025, // or $v0, $t0, $zero
            ];
            assert_eq!(
                extract_flash_handle_vram(&gcc_body, BASE, BASE),
                Some(0x8012_3400)
            );

            // Conflicting $v0 return value fails closed.
            let mut wrong_ret = gcc_body.clone();
            *wrong_ret.last_mut().unwrap() = 0x2502_0004; // addiu $v0, $t0, 4
            assert_eq!(extract_flash_handle_vram(&wrong_ret, BASE, BASE), None);

            // Conflicting field base fails closed.
            let mut bad_field = gcc_body.clone();
            bad_field[13] = 0xad09_0010; // baseAddress at +16 instead of +12
            assert_eq!(extract_flash_handle_vram(&bad_field, BASE, BASE), None);

            // Unaligned handle fails closed.
            let mut unaligned = gcc_body.clone();
            unaligned[2] = 0x2508_3402;
            assert_eq!(extract_flash_handle_vram(&unaligned, BASE, BASE), None);

            // Handle outside 8 MiB RDRAM (or straddling its 116-byte tail) fails closed.
            let mut beyond_rdram = gcc_body.clone();
            beyond_rdram[1] = lui(8, 0x8080);
            beyond_rdram[2] = 0x2508_0000;
            assert_eq!(extract_flash_handle_vram(&beyond_rdram, BASE, BASE), None);
            let mut straddles_rdram_end = gcc_body.clone();
            straddles_rdram_end[1] = lui(8, 0x8080);
            straddles_rdram_end[2] = 0x2508_ff90; // 0x807f_ff90 + 116 > 0x8080_0000
            assert_eq!(
                extract_flash_handle_vram(&straddles_rdram_end, BASE, BASE),
                None
            );
            let mut exact_rdram_end = gcc_body.clone();
            exact_rdram_end[1] = lui(8, 0x8080);
            exact_rdram_end[2] = 0x2508_ff8c; // 0x807f_ff8c + 116 == 0x8080_0000
            assert_eq!(
                extract_flash_handle_vram(&exact_rdram_end, BASE, BASE),
                Some(0x807f_ff8c)
            );

            // Fewer than 4 agreeing fields fails closed.
            let mut too_few = gcc_body.clone();
            too_few[12] = 0; // drop +7 store
            too_few[13] = 0; // drop +12 store
            assert_eq!(extract_flash_handle_vram(&too_few, BASE, BASE), None);

            // Unknown $v0 (clobbered by load/call) still succeeds when >=4 fields agree.
            let mut unknown_v0 = gcc_body.clone();
            *unknown_v0.last_mut().unwrap() = 0x8fa2_0000; // lw $v0, 0($sp)
            assert_eq!(
                extract_flash_handle_vram(&unknown_v0, BASE, BASE),
                Some(0x8012_3400)
            );

            // Intervening `jal` clobbers caller-saved $t0 after its delay slot.
            let mut jal_clobbers = vec![
                0x27bd_ffe0,
                lui(8, 0x8012),
                0x2508_3400, // $t0 = 0x8012_3400
                0x0c00_1000, // jal 0x8000_4000
                0x0000_0000, // nop (delay slot)
                lui(9, 0xa800),
                li(10, 8),
                0xa10a_0004,
                li(10, 5),
                0xa10a_0005,
                li(10, 0x0f),
                0xa10a_0006,
                li(10, 2),
                0xa10a_0007,
                0xad09_000c,
                0x03e0_0008,
                0x0100_1025,
            ];
            assert_eq!(extract_flash_handle_vram(&jal_clobbers, BASE, BASE), None);
            // REGIMM `bgezal` (opcode 0x01, rt 0x11) also clobbers caller-saved $t0.
            jal_clobbers[3] = 0x0411_0002; // bgezal $zero, +2
            assert_eq!(extract_flash_handle_vram(&jal_clobbers, BASE, BASE), None);
        }

        /// Older libultra `osFlashWriteArray` issues only 0xA5 (no 0xB4) and
        /// starts directly at `addiu $sp, $sp, -N`.
        #[test]
        fn old_libultra_write_array_without_b4_or_hoisted_prologue_resolves() {
            let mut words = vec![0u32; 0x400];
            let body = write_array(false, false);
            let index = (0x100 / 4) as usize;
            words[index..index + body.len()].copy_from_slice(&body);
            let found = discover_flash_host_bindings(&words, BASE, &anchors());
            assert_eq!(
                found,
                vec![HostBinding {
                    symbol: HostBindingSymbol::OsFlashWriteArray,
                    vram: BASE + 0x100,
                }]
            );
        }

        /// Compiler-hoisted global-address loads ahead of `addiu $sp, $sp, -N`
        /// resolve to the true entry, while a preceding routine's `jr $ra` or
        /// `j` delay slot is never absorbed.
        #[test]
        fn scheduled_prologue_recovers_entry_without_absorbing_delay_slots() {
            let mut words = vec![0u32; 0x400];
            // Case 1: hoisted `lui` + `addiu` + `lw` before `addiu $sp, $sp, -24`.
            let clear_entry = 0x100 / 4;
            words[clear_entry] = lui(4, 0x8010);
            words[clear_entry + 1] = 0x2484_4ee0; // addiu $a0, $a0, 0x4ee0
            words[clear_entry + 2] = 0x8c85_000c; // lw    $a1, 12($a0)
            let clear = clear_status();
            words[clear_entry + 3..clear_entry + 3 + clear.len()].copy_from_slice(&clear);

            // Case 2: preceding leaf function ends in `jr $ra; lui $v0, 0x8001`
            // immediately before `write_buffer` with zero `nop` padding.
            let wb_entry = 0x200 / 4;
            words[wb_entry - 2] = 0x03e0_0008; // jr    $ra
            words[wb_entry - 1] = lui(2, 0x8001); // delay slot of preceding jr $ra
            let wb = write_buffer();
            words[wb_entry..wb_entry + wb.len()].copy_from_slice(&wb);

            // Case 3: preceding data words that decode as `lui`/`lw` must NOT
            // be absorbed when a direct `jal` targets the `addiu $sp` entry.
            let id_entry = 0x300 / 4;
            words[id_entry - 2] = lui(3, 0x8009);
            words[id_entry - 1] = 0x8c63_0b90;
            let id = read_id();
            words[id_entry..id_entry + id.len()].copy_from_slice(&id);
            words[0x380 / 4] = jal_to(BASE + 0x300);

            // Case 4: compiler hoists an arbitrary non-`$sp` instruction (e.g.
            // `sll $a0, $a0, 1`) ahead of `addiu $sp`, confirmed by `jal`.
            let arr_entry = 0x3a0 / 4;
            words[arr_entry] = 0x0004_2040; // sll $a0, $a0, 1
            let arr = write_array(false, false);
            words[arr_entry + 1..arr_entry + 1 + arr.len()].copy_from_slice(&arr);
            words[0x3e0 / 4] = jal_to(BASE + 0x3a0);

            let found = discover_flash_host_bindings(&words, BASE, &anchors());
            let mut rendered = found
                .iter()
                .map(|binding| (binding.symbol, binding.vram))
                .collect::<Vec<_>>();
            rendered.sort_by_key(|entry| entry.1);
            assert_eq!(
                rendered,
                vec![
                    (HostBindingSymbol::OsFlashClearStatus, BASE + 0x100),
                    (HostBindingSymbol::OsFlashWriteBuffer, BASE + 0x200),
                    (HostBindingSymbol::OsFlashReadId, BASE + 0x300),
                    (HostBindingSymbol::OsFlashWriteArray, BASE + 0x3a0),
                ]
            );
        }

        /// The command-issuing roles are resolved against the title's OWN
        /// programmed-IO wrappers. Without them there is no anchor, and
        /// claiming a match anyway is what would produce corpus false
        /// positives -- fourteen titles carry the same command constants.
        #[test]
        fn command_roles_need_the_programmed_io_anchors() {
            let found = discover_flash_host_bindings(&image(), BASE, &[]);
            assert_eq!(
                found
                    .iter()
                    .map(|binding| binding.symbol)
                    .collect::<Vec<_>>(),
                vec![HostBindingSymbol::OsFlashInit],
                "only the unparameterised role may resolve without anchors"
            );
        }

        /// Erase is 0x4B/0x3C then 0x78. Dropping either published command word
        /// must stop the match, and non-blocking `osFlashAllEraseThrough`
        /// (0x3C + 0x78 with no status poll) must not match `OsFlashAllErase`.
        #[test]
        fn both_documented_erase_commands_are_load_bearing() {
            for (symbol, offset, immediates) in [
                (
                    HostBindingSymbol::OsFlashSectorErase,
                    0x200usize,
                    [0x4b00u16, 0x7800],
                ),
                (
                    HostBindingSymbol::OsFlashAllErase,
                    0x700usize,
                    [0x3c00u16, 0x7800],
                ),
            ] {
                for immediate in immediates {
                    let mut words = image();
                    let index = offset / 4;
                    for word in words[index..index + 16].iter_mut() {
                        if op(*word) == 0x0f && (*word as u16) == immediate {
                            *word = 0;
                        }
                    }
                    let found = discover_flash_host_bindings(&words, BASE, &anchors());
                    assert!(
                        !found.iter().any(|b| b.symbol == symbol),
                        "{symbol:?}: command {immediate:#06x} must be required"
                    );
                }
            }

            // Adding `osFlashAllEraseThrough` beside `osFlashAllErase` must not
            // create ambiguity or misclassify the through-erase routine.
            let mut words = image();
            let through = all_erase_through();
            let idx = 0xa00 / 4;
            words[idx..idx + through.len()].copy_from_slice(&through);
            let found = discover_flash_host_bindings(&words, BASE, &anchors());
            assert_eq!(
                found
                    .iter()
                    .find(|b| b.symbol == HostBindingSymbol::OsFlashAllErase)
                    .map(|b| b.vram),
                Some(BASE + 0x700)
            );
        }

        /// Negative checks for ReadId, WriteBuffer, WriteArray, ReadStatus, and
        /// ClearStatus: removing load-bearing protocol constants or adding
        /// forbidden features must reject each role cleanly.
        #[test]
        fn remaining_flash_command_clauses_are_load_bearing() {
            // ReadId requires 0xE1 and the 8-byte DMA length.
            for (label, mutate) in [
                (
                    "drop 0xE1",
                    (|w: &mut u32| {
                        if op(*w) == 0x0f && (*w as u16) == 0xe100 {
                            *w = 0;
                        }
                    }) as fn(&mut u32),
                ),
                (
                    "drop li 8",
                    (|w: &mut u32| {
                        if op(*w) == 0x09 && rs(*w) == 0 && (*w as u16) == 8 {
                            *w = 0;
                        }
                    }) as fn(&mut u32),
                ),
            ] {
                let mut words = image();
                for word in words[0x400 / 4..0x400 / 4 + 16].iter_mut() {
                    mutate(word);
                }
                let found = discover_flash_host_bindings(&words, BASE, &anchors());
                assert!(
                    !found
                        .iter()
                        .any(|b| b.symbol == HostBindingSymbol::OsFlashReadId),
                    "OsFlashReadId must reject when {label}"
                );
            }

            // WriteBuffer requires 0xB4 and 0x80, and must reject 0xA5.
            for (label, mutate) in [
                (
                    "drop 0xB4",
                    (|w: &mut u32| {
                        if op(*w) == 0x0f && (*w as u16) == 0xb400 {
                            *w = 0;
                        }
                    }) as fn(&mut u32),
                ),
                (
                    "drop li 0x80",
                    (|w: &mut u32| {
                        if op(*w) == 0x09 && rs(*w) == 0 && (*w as u16) == 0x80 {
                            *w = 0;
                        }
                    }) as fn(&mut u32),
                ),
            ] {
                let mut words = image();
                for word in words[0x800 / 4..0x800 / 4 + 10].iter_mut() {
                    mutate(word);
                }
                let found = discover_flash_host_bindings(&words, BASE, &anchors());
                assert!(
                    !found
                        .iter()
                        .any(|b| b.symbol == HostBindingSymbol::OsFlashWriteBuffer),
                    "OsFlashWriteBuffer must reject when {label}"
                );
            }

            // WriteArray requires 0xA5 and a status-poll backward branch.
            for (label, mutate) in [
                (
                    "drop 0xA5",
                    (|w: &mut u32| {
                        if op(*w) == 0x0f && (*w as u16) == 0xa500 {
                            *w = 0;
                        }
                    }) as fn(&mut u32),
                ),
                (
                    "drop backward branch",
                    (|w: &mut u32| {
                        if matches!(op(*w), 4 | 5) && imm(*w) < 0 {
                            *w = 0;
                        }
                    }) as fn(&mut u32),
                ),
            ] {
                let mut words = image();
                for word in words[0x900 / 4..0x900 / 4 + 20].iter_mut() {
                    mutate(word);
                }
                let found = discover_flash_host_bindings(&words, BASE, &anchors());
                assert!(
                    !found
                        .iter()
                        .any(|b| b.symbol == HostBindingSymbol::OsFlashWriteArray),
                    "OsFlashWriteArray must reject when {label}"
                );
            }

            // ReadStatus requires `sb` and rejects backward branches.
            let mut words = image();
            for word in words[0x500 / 4..0x500 / 4 + 16].iter_mut() {
                if op(*word) == 0x28 {
                    *word = 0;
                }
            }
            let found = discover_flash_host_bindings(&words, BASE, &anchors());
            assert!(
                !found
                    .iter()
                    .any(|b| b.symbol == HostBindingSymbol::OsFlashReadStatus),
                "OsFlashReadStatus must require sb"
            );

            let mut words = image();
            let mut status_with_loop = read_status();
            // Insert a backward `bnez` before `jr $ra` while preserving all
            // other ReadStatus clauses (`0xD2`, `epi_write`, `epi_read`, `sb`).
            let ret_pos = status_with_loop.len() - 2;
            status_with_loop.insert(ret_pos, 0x1440_fffb);
            let status_idx = 0x500 / 4;
            words[status_idx..status_idx + status_with_loop.len()]
                .copy_from_slice(&status_with_loop);
            let found = discover_flash_host_bindings(&words, BASE, &anchors());
            assert!(
                !found
                    .iter()
                    .any(|b| b.symbol == HostBindingSymbol::OsFlashReadStatus),
                "OsFlashReadStatus must reject a backward branch"
            );

            // ClearStatus requires `epi_read` to be absent even when both
            // `epi_write` calls remain intact.
            let mut words = image();
            let mut clear_with_read = clear_status();
            let clear_ret = clear_with_read.len() - 2;
            clear_with_read.splice(clear_ret..clear_ret, [jal_to(EPI_READ), 0]);
            let clear_idx = 0x600 / 4;
            words[clear_idx..clear_idx + clear_with_read.len()].copy_from_slice(&clear_with_read);
            let found = discover_flash_host_bindings(&words, BASE, &anchors());
            assert!(
                !found
                    .iter()
                    .any(|b| b.symbol == HostBindingSymbol::OsFlashClearStatus),
                "OsFlashClearStatus must reject epi_read with >=2 epi_write intact"
            );

            // Symmetric command exclusions: mixing 0x3C into SectorErase or
            // 0x4B into AllErase must reject the mutated role.
            let mut words = image();
            let mut mixed_sector = sector_erase();
            mixed_sector.insert(1, lui(7, 0x3c00));
            words[0x200 / 4..0x200 / 4 + mixed_sector.len()].copy_from_slice(&mixed_sector);
            let found = discover_flash_host_bindings(&words, BASE, &anchors());
            assert!(
                !found
                    .iter()
                    .any(|b| b.symbol == HostBindingSymbol::OsFlashSectorErase),
                "OsFlashSectorErase must reject 0x3C"
            );

            let mut words = image();
            let mut mixed_all = all_erase();
            mixed_all.insert(1, lui(7, 0x4b00));
            words[0x700 / 4..0x700 / 4 + mixed_all.len()].copy_from_slice(&mixed_all);
            let found = discover_flash_host_bindings(&words, BASE, &anchors());
            assert!(
                !found
                    .iter()
                    .any(|b| b.symbol == HostBindingSymbol::OsFlashAllErase),
                "OsFlashAllErase must reject 0x4B"
            );
        }

        /// Duplicate matches for one Flash role are dropped as ambiguous
        /// without suppressing the other unique roles.
        #[test]
        fn duplicate_flash_role_is_omitted_without_poisoning_siblings() {
            let mut words = image();
            let dup = all_erase();
            let idx = 0xa00 / 4;
            words[idx..idx + dup.len()].copy_from_slice(&dup);
            let found = discover_flash_host_bindings(&words, BASE, &anchors());
            assert!(
                !found
                    .iter()
                    .any(|b| b.symbol == HostBindingSymbol::OsFlashAllErase),
                "ambiguous OsFlashAllErase must be dropped"
            );
            assert_eq!(found.len(), 8, "all 8 other Flash roles remain unique");
        }

        /// Every published handle field is load-bearing for init.
        #[test]
        fn each_published_handle_field_is_load_bearing() {
            for value in [8u16, 5, 0x0c, 0x0f, 2, 1] {
                let mut words = image();
                let index = ((BASE + 0x100 - BASE) / 4) as usize;
                for word in words[index..index + 18].iter_mut() {
                    if op(*word) == 9 && rs(*word) == 0 && (*word as u16) == value {
                        *word = 0;
                    }
                }
                let found = discover_flash_host_bindings(&words, BASE, &anchors());
                assert!(
                    !found
                        .iter()
                        .any(|b| b.symbol == HostBindingSymbol::OsFlashInit),
                    "handle field {value:#x} must be required"
                );
            }
        }

        /// A title with no FlashRAM resolves nothing, without erroring.
        #[test]
        fn a_title_without_flash_yields_no_bindings() {
            let words = vec![0u32; 0x400];
            assert!(discover_flash_host_bindings(&words, BASE, &anchors()).is_empty());
        }

        /// These roles stay out of the gated catalog, like the programmed-IO
        /// pair, so the titles that resolve 15/15 keep doing so.
        #[test]
        fn flash_roles_are_not_part_of_the_gated_catalog() {
            for symbol in FLASH_HOST_SYMBOLS {
                assert!(
                    !WM_BLOCK_RUNTIME_HOST_SYMBOLS.contains(&symbol),
                    "{symbol:?} must remain optional"
                );
            }
        }
    }
}

/// Validated external-reference fallback for the WM-block host-binding gate.
///
/// These tests model the World Tour scenario: a resident libultra image where a
/// handful of roles resolve by recognizer (including `osEPiStartDma` and
/// `osSetThreadPri`, whose already-working recognizers give the AGREEMENT
/// proof) and the remainder do not, so an external decompilation's symbol table
/// supplies the rest -- but only after validation. The image is the same
/// synthetic 15/15 fixture the recognizer-only test uses; roles are made
/// non-unique (by appending a duplicate copy) so their recognizer no longer
/// resolves while the routine at the real entry still shape-validates, exactly
/// the recognizer-does-not-resolve / external-names-the-real-address split the
/// mechanism exists to bridge.
mod external_reference_fallback {
    use super::*;

    fn jal(pc: u32, target: u32) -> u32 {
        assert_eq!((pc + 4) & 0xf000_0000, target & 0xf000_0000);
        0x0c00_0000 | (target >> 2 & 0x03ff_ffff)
    }

    fn create_thread_fixture(pc: u32) -> [u32; 42] {
        let mut words = [0; 42];
        words[0] = 0x27bd_ffe8;
        words[2] = 0x0080_9821;
        words[7] = 0x2402_0001;
        words[8] = 0x00e0_4825;
        words[10] = 0xae62_0100;
        words[11] = 0xae63_0104;
        words[12] = 0xae62_0118;
        words[13] = 0xae62_0128;
        words[14] = 0xae65_0014;
        words[15] = 0xae60_0000;
        words[16] = 0xae60_0008;
        words[17] = 0xae66_011c;
        words[18] = 0xae68_0038;
        words[19] = 0xae69_003c;
        words[20] = 0xae64_012c;
        words[21] = 0xae60_0018;
        words[22] = 0xa662_0010;
        words[23] = 0xa660_0012;
        words[24] = 0x8fa2_002c;
        words[25] = 0xae62_0004;
        words[32] = 0x8fab_0028;
        words[34] = 0xae6a_00f0;
        words[35] = 0xae6b_00f4;
        words[38] = jal(pc + 38 * 4, pc + 0x1000);
        words[40] = 0x03e0_0008;
        words[41] = 0;
        words
    }

    /// Build the full synthetic 15/15 WM-block image and return it together with
    /// its base VA and the true entry address of every one of the fifteen roles.
    /// Byte-for-byte the fixture from
    /// `structural_roles_produce_addresses_without_address_signatures`, so this
    /// image is known to resolve 15/15 by recognizer alone.
    pub(super) fn wm_block_15_image() -> (Vec<u32>, u32, BTreeMap<HostBindingSymbol, u32>) {
        let base = 0x8000_0000u32;
        let create_index = 8usize;
        let epi_index = 48usize;
        let recv_index = 80usize;
        let send_index = 180usize;
        let create_thread_index = 240usize;
        let start_thread_index = 290usize;
        let set_event_index = 324usize;
        let get_thread_pri_index = 352usize;
        let set_thread_pri_index = 360usize;
        let sp_task_load_index = 420usize;
        let sp_task_start_go_index = 560usize;
        let sp_task_yield_index = 580usize;
        let sp_task_yielded_index = 600usize;
        let set_timer_index = 650usize;
        let loader_index = 120usize;
        let mut words = vec![0u32; 760];
        words[create_index..create_index + 9].copy_from_slice(&[
            0x3c02_8123,
            0x2442_4560,
            0xac82_0000,
            0xac82_0004,
            0xac80_0008,
            0xac80_000c,
            0xac86_0010,
            0x03e0_0008,
            0xac85_0014,
        ]);
        words[epi_index..epi_index + 15].copy_from_slice(&[
            0x3c02_8123,
            0x8c42_4560,
            0x27bd_ffe8,
            0xafb0_0010,
            0x00a0_8021,
            0x1440_0003,
            0xafbf_0014,
            0x0800_1234,
            0x2402_ffff,
            0x14c0_0003,
            0xae04_0014,
            0x0800_1235,
            0x2402_000f,
            0x2402_0010,
            0xa602_0000,
        ]);
        let create = base + create_index as u32 * 4;
        let epi = base + epi_index as u32 * 4;
        let recv = base + recv_index as u32 * 4;
        words[loader_index] = jal(base + loader_index as u32 * 4, create);
        words[loader_index + 20] = jal(base + (loader_index + 20) as u32 * 4, epi);
        words[loader_index + 25] = 0x27a4_0010;
        words[loader_index + 26] = 0x27a5_002c;
        words[loader_index + 27] = jal(base + (loader_index + 27) as u32 * 4, recv);
        words[loader_index + 28] = 0x2406_0001;
        let send = base + send_index as u32 * 4;
        let send_words = &mut words[send_index..send_index + 57];
        send_words[0] = 0x27bd_ffd0;
        send_words[2] = 0x0080_8021;
        send_words[4] = 0x00a0_a821;
        send_words[6] = 0x00c0_9021;
        send_words[10] = jal(send + 40, base + 0x1000);
        send_words[12] = 0x8e03_0008;
        send_words[13] = 0x8e04_0010;
        send_words[14] = 0x0064_182a;
        send_words[34] = 0x8e03_000c;
        send_words[35] = 0x8e04_0008;
        send_words[36] = 0x8e02_0010;
        send_words[37] = 0x0064_1821;
        send_words[38] = 0x0062_001a;
        send_words[48] = 0x0000_1010;
        send_words[49] = 0x8e03_0014;
        send_words[50] = 0x0002_1080;
        send_words[51] = 0x0043_1021;
        send_words[52] = 0xac55_0000;
        send_words[53] = 0x8e02_0008;
        send_words[55] = 0x2442_0001;
        send_words[56] = 0xae02_0008;
        let create_thread = base + create_thread_index as u32 * 4;
        words[create_thread_index..create_thread_index + 42]
            .copy_from_slice(&create_thread_fixture(create_thread));
        let start_thread = base + start_thread_index as u32 * 4;
        let start_words = &mut words[start_thread_index..start_thread_index + 15];
        start_words[0] = 0x27bd_ffe0;
        start_words[2] = 0x0080_8021;
        start_words[5] = jal(start_thread + 5 * 4, base + 0x1000);
        start_words[7] = 0x9603_0010;
        start_words[9] = 0x2402_0001;
        start_words[10] = 0x1062_0008;
        start_words[11] = 0x2402_0008;
        start_words[12] = 0x1462_001e;
        start_words[13] = 0x2402_0002;
        start_words[14] = 0xa602_0010;
        let set_event = base + set_event_index as u32 * 4;
        let event_words = &mut words[set_event_index..set_event_index + 23];
        event_words[0] = 0x27bd_ffe0;
        event_words[1] = 0xafb0_0010;
        event_words[2] = 0x0080_8021;
        event_words[3] = 0xafb1_0014;
        event_words[4] = 0x00a0_8821;
        event_words[5] = 0xafb2_0018;
        event_words[6] = 0xafbf_001c;
        event_words[7] = jal(set_event + 7 * 4, base + 0x1000);
        event_words[8] = 0x00c0_9021;
        event_words[9] = 0x0010_80c0;
        event_words[10] = 0x3c03_8123;
        event_words[11] = 0x2463_df30;
        event_words[12] = 0x0203_8021;
        event_words[13] = 0x0040_2021;
        event_words[14] = 0xae11_0000;
        event_words[15] = jal(set_event + 15 * 4, base + 0x1040);
        event_words[16] = 0xae12_0004;
        event_words[17] = 0x8fbf_001c;
        event_words[18] = 0x8fb2_0018;
        event_words[19] = 0x8fb1_0014;
        event_words[20] = 0x8fb0_0010;
        event_words[21] = 0x03e0_0008;
        event_words[22] = 0x27bd_0020;
        let get_thread_pri = base + get_thread_pri_index as u32 * 4;
        words[get_thread_pri_index..get_thread_pri_index + 6].copy_from_slice(&[
            0x1480_0003,
            0,
            0x3c04_8123,
            0x8c84_4560,
            0x03e0_0008,
            0x8c82_0004,
        ]);
        let set_thread_pri = base + set_thread_pri_index as u32 * 4;
        let pri_words = &mut words[set_thread_pri_index..set_thread_pri_index + 20];
        pri_words[0] = 0x27bd_ffe0;
        pri_words[2] = 0x0080_8021;
        pri_words[4] = 0x00a0_8821;
        pri_words[6] = jal(set_thread_pri + 6 * 4, base + 0x1000);
        pri_words[8] = 0x1600_0003;
        pri_words[9] = 0x0040_9021;
        pri_words[10] = 0x3c10_8123;
        pri_words[11] = 0x8e10_4560;
        pri_words[12] = 0x8e02_0004;
        pri_words[13] = 0x1051_001c;
        pri_words[15] = 0x3c02_8123;
        pri_words[16] = 0x8c42_4560;
        pri_words[17] = 0x1202_000b;
        pri_words[18] = 0xae11_0004;
        let sp_task_load = base + sp_task_load_index as u32 * 4;
        let load_words = &mut words[sp_task_load_index..sp_task_load_index + 131];
        load_words[0] = 0x27bd_ffe0;
        load_words[2] = 0x0080_8021;
        load_words[6] = 0x0220_2821;
        load_words[8] = jal(sp_task_load + 8 * 4, base + 0x1700);
        load_words[9] = 0x2406_0040;
        load_words[68] = 0x3042_0001;
        load_words[69] = 0x1040_0019;
        load_words[79] = 0x8e02_0004;
        load_words[80] = 0x2403_fffe;
        load_words[81] = 0x0043_1024;
        load_words[82] = 0xae02_0004;
        load_words[85] = 0x3042_0004;
        load_words[86] = 0x1040_0008;
        load_words[88] = 0x8e02_0038;
        load_words[94] = 0x0220_2021;
        load_words[95] = jal(sp_task_load + 95 * 4, base + 0x1710);
        load_words[96] = 0x2405_0040;
        load_words[97] = jal(sp_task_load + 97 * 4, base + 0x1800);
        load_words[98] = 0x2404_2b00;
        load_words[100] = 0x3c04_0400;
        load_words[101] = jal(sp_task_load + 101 * 4, base + 0x1810);
        load_words[102] = 0x3484_1000;
        load_words[106] = 0x2404_0001;
        load_words[107] = 0x3c05_0400;
        load_words[108] = 0x34a5_0fc0;
        load_words[110] = jal(sp_task_load + 110 * 4, base + 0x1820);
        load_words[111] = 0x2407_0040;
        load_words[114] = jal(sp_task_load + 114 * 4, base + 0x1830);
        load_words[115] = 0x1440_0001;
        load_words[119] = 0x8e26_0008;
        load_words[120] = 0x8e27_000c;
        load_words[121] = 0x3c05_0400;
        load_words[122] = jal(sp_task_load + 122 * 4, base + 0x1820);
        load_words[123] = 0x34a5_1000;
        load_words[129] = 0x03e0_0008;
        load_words[130] = 0x27bd_0020;
        let sp_task_start_go = base + sp_task_start_go_index as u32 * 4;
        words[sp_task_start_go_index..sp_task_start_go_index + 11].copy_from_slice(&[
            0x27bd_ffe8,
            0xafbf_0010,
            jal(sp_task_start_go + 2 * 4, base + 0x1830),
            0,
            0x1440_fffd,
            0,
            jal(sp_task_start_go + 6 * 4, base + 0x1800),
            0x2404_0125,
            0x8fbf_0010,
            0x03e0_0008,
            0x27bd_0018,
        ]);
        let sp_task_yield = base + sp_task_yield_index as u32 * 4;
        words[sp_task_yield_index..sp_task_yield_index + 7].copy_from_slice(&[
            0x27bd_ffe8,
            0xafbf_0010,
            jal(sp_task_yield + 2 * 4, base + 0x1800),
            0x2404_0400,
            0x8fbf_0010,
            0x03e0_0008,
            0x27bd_0018,
        ]);
        let sp_task_yielded = base + sp_task_yielded_index as u32 * 4;
        words[sp_task_yielded_index..sp_task_yielded_index + 19].copy_from_slice(&[
            0x27bd_ffe8,
            0xafb0_0010,
            0xafbf_0014,
            jal(sp_task_yielded + 3 * 4, base + 0x1840),
            0x0080_8021,
            0x0002_2202,
            0x3042_0080,
            0x1040_0006,
            0x3084_0001,
            0x8e02_0004,
            0x2403_fffd,
            0x0044_1025,
            0x0043_1024,
            0xae02_0004,
            0x0080_1021,
            0x8fbf_0014,
            0x8fb0_0010,
            0x03e0_0008,
            0x27bd_0018,
        ]);
        let set_timer = base + set_timer_index as u32 * 4;
        let timer_words = &mut words[set_timer_index..set_timer_index + 75];
        timer_words[0] = 0x27bd_ffe0;
        timer_words[1] = 0x8fa2_0030;
        timer_words[2] = 0x8fa3_0034;
        timer_words[4] = 0x0080_8021;
        timer_words[8] = 0xae00_0000;
        timer_words[9] = 0xae00_0004;
        timer_words[10] = 0xae06_0010;
        timer_words[11] = 0xae07_0014;
        timer_words[12] = 0xae02_0008;
        timer_words[13] = 0xae03_000c;
        timer_words[14] = 0x8fa4_0038;
        timer_words[15] = 0x8fa5_003c;
        timer_words[17] = 0xae04_0018;
        timer_words[19] = 0xae04_0018;
        timer_words[20] = 0xae02_0010;
        timer_words[21] = 0xae03_0014;
        timer_words[22] = 0xae04_0018;
        timer_words[23] = jal(set_timer + 23 * 4, base + 0x1900);
        timer_words[24] = 0xae05_001c;
        timer_words[30] = jal(set_timer + 30 * 4, base + 0x1910);
        timer_words[58] = jal(set_timer + 58 * 4, base + 0x1920);
        timer_words[59] = 0x0200_2021;
        timer_words[64] = jal(set_timer + 64 * 4, base + 0x1930);
        timer_words[66] = jal(set_timer + 66 * 4, base + 0x1940);
        timer_words[68] = 0x0000_1021;
        timer_words[73] = 0x03e0_0008;
        timer_words[74] = 0x27bd_0020;
        let si_device_busy = base + words.len() as u32 * 4;
        words.extend([
            0x3c02_a480,
            0x3442_0018,
            0x8c42_0000,
            0x3042_0003,
            0x03e0_0008,
            0x0002_102b,
        ]);
        words.extend([0; 5]);

        let mut addresses = BTreeMap::new();
        addresses.insert(HostBindingSymbol::OsCreateMesgQueue, create);
        addresses.insert(HostBindingSymbol::OsCreateThread, create_thread);
        addresses.insert(HostBindingSymbol::OsEPiStartDma, epi);
        addresses.insert(HostBindingSymbol::OsGetThreadPri, get_thread_pri);
        addresses.insert(HostBindingSymbol::OsRecvMesg, recv);
        addresses.insert(HostBindingSymbol::OsSendMesg, send);
        addresses.insert(HostBindingSymbol::OsSetEventMesg, set_event);
        addresses.insert(HostBindingSymbol::OsSiDeviceBusy, si_device_busy);
        addresses.insert(HostBindingSymbol::OsSetThreadPri, set_thread_pri);
        addresses.insert(HostBindingSymbol::OsSetTimer, set_timer);
        addresses.insert(HostBindingSymbol::OsSpTaskLoad, sp_task_load);
        addresses.insert(HostBindingSymbol::OsSpTaskStartGo, sp_task_start_go);
        addresses.insert(HostBindingSymbol::OsSpTaskYield, sp_task_yield);
        addresses.insert(HostBindingSymbol::OsSpTaskYielded, sp_task_yielded);
        addresses.insert(HostBindingSymbol::OsStartThread, start_thread);
        (words, base, addresses)
    }

    #[test]
    fn structural_receive_reconciles_with_overlay_call_chain() {
        use HostBindingProbeOutcome as Outcome;
        let (mut words, base, addresses) = wm_block_15_image();
        let symbol = HostBindingSymbol::OsRecvMesg;
        let chain = addresses[&symbol];
        let structural = base + words.len() as u32 * 4;
        let receive_call = words
            .iter()
            .position(|&word| word == jal(base, chain))
            .unwrap();
        words.extend(super::standalone_message_bindings::receive(false));

        let candidates = vec![chain, structural];
        assert_eq!(
            discover_overlay_loader_host_bindings(&words, base),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol,
                candidates: candidates.clone(),
            })
        );
        let probe_receive = |words: &[u32]| {
            probe_wm_block_runtime_host_bindings(words, base)
                .into_iter()
                .find_map(|(candidate, outcome)| (candidate == symbol).then_some(outcome))
                .unwrap()
        };
        assert_eq!(probe_receive(&words), Outcome::Ambiguous { candidates });

        for overlay_target in [None, Some(structural)] {
            words[receive_call] = overlay_target.map_or(0, |target| jal(base, target));
            let bindings = discover_overlay_loader_host_bindings(&words, base).unwrap();
            assert!(bindings.contains(&HostBinding {
                symbol,
                vram: structural,
            }));
            assert_eq!(probe_receive(&words), Outcome::Resolved { vram: structural });
        }
    }

    /// The recognizer-only fixture resolves 15/15 by recognizer, so it is the
    /// right base to model the World Tour split on. Sanity-check that first.
    #[test]
    fn the_base_image_resolves_15_of_15_by_recognizer() {
        let (words, base, addresses) = wm_block_15_image();
        let discovered = discover_wm_block_runtime_host_bindings(&words, base).unwrap();
        assert_eq!(discovered.len(), 15);
        for binding in &discovered {
            assert_eq!(
                Some(&binding.vram),
                addresses.get(&binding.symbol),
                "recognizer address for {:?}",
                binding.symbol
            );
        }
    }

    /// A World Tour external symbol table over the same image reaches 15/15:
    /// `osEPiStartDma` and `osSetThreadPri` resolve by recognizer AND the table
    /// names the same address (AGREEMENT), while the roles the recognizer does
    /// not uniquely resolve are bound from the shape-validated external address.
    #[test]
    #[ignore = "needs WT_ROM"]
    fn world_tour_external_table_reaches_15_of_15_with_agreement_and_validation() {
        if let Ok(path) = std::env::var("WT_ROM") {
            let source = std::fs::read(path).expect("reading WT_ROM");
            let rom = crate::normalize(&source).expect("normalizing WT_ROM");
            let mut facts = crate::FactDb::new();
            let discovery = crate::banks::discover_boot_bank(&rom, &mut facts);
            assert!(matches!(discovery, crate::banks::BootBankDiscovery::Proven { .. }));
            let va_start = facts
                .proven_rom_mappings()
                .into_iter()
                .find_map(|fact| match fact {
                    crate::Fact::RomMapping { bank, va_start, .. }
                        if bank == crate::banks::BOOT_BANK => Some(*va_start),
                    _ => None,
                })
                .expect("WT boot-bank mapping");
            let start = crate::banks::BOOT_COPY_ROM_START as usize;
            let end = start + crate::banks::BOOT_COPY_SIZE as usize;
            let words = rom.bytes[start..end]
                .chunks_exact(4)
                .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap()))
                .collect::<Vec<_>>();
            let outcomes: BTreeMap<_, _> = probe_wm_block_runtime_host_bindings(&words, va_start)
                .into_iter()
                .collect();
            eprintln!("WT host-binding outcomes: {outcomes:#x?}");
            for (symbol, expected) in [
                (HostBindingSymbol::OsSpTaskLoad, 0x8001_29fc),
                (HostBindingSymbol::OsSpTaskStartGo, 0x8001_2b8c),
                (HostBindingSymbol::OsSpTaskYield, 0x8001_2c80),
                (HostBindingSymbol::OsSpTaskYielded, 0x8001_2760),
                (HostBindingSymbol::OsStartThread, 0x8001_16b0),
                (HostBindingSymbol::OsSendMesg, 0x8001_1c20),
                (HostBindingSymbol::OsRecvMesg, 0x8001_1f00),
                (HostBindingSymbol::OsSetEventMesg, 0x8001_25e0),
                (HostBindingSymbol::OsSiDeviceBusy, 0x8002_5250),
                (HostBindingSymbol::OsSetTimer, 0x8002_3820),
            ] {
                assert_eq!(
                    outcomes.get(&symbol),
                    Some(&HostBindingProbeOutcome::Resolved { vram: expected }),
                    "WT resolution for {symbol:?}: {:?}",
                    outcomes.get(&symbol),
                );
            }
            let discovered = discover_wm_block_runtime_host_bindings(&words, va_start)
                .expect("WT recognizer-only 15/15 discovery");
            assert_eq!(discovered.len(), WM_BLOCK_RUNTIME_HOST_SYMBOLS.len());
            return;
        }
        let (mut words, base, addresses) = wm_block_15_image();

        // Force ~10 roles to stop resolving uniquely by appending a duplicate of
        // each routine: the recognizer now sees two structural matches and
        // reports the role ambiguous, but the routine at the real entry still
        // shape-validates. `osEPiStartDma` and `osSetThreadPri` are deliberately
        // left recognizer-unique to carry the agreement proof, and the derived
        // roles' prerequisites (osCreateMesgQueue for recv; osSpTaskLoad for
        // start-go/yield) are kept recognizer-unique so the derived shapes stay
        // validatable.
        //
        // Roles left recognizer-resolved: OsEPiStartDma, OsSetThreadPri (both
        // for agreement) plus OsCreateMesgQueue and OsSpTaskLoad (prerequisites).
        let duplicate: &[(HostBindingSymbol, usize)] = &[
            (HostBindingSymbol::OsCreateThread, 42),
            (HostBindingSymbol::OsGetThreadPri, 6),
            (HostBindingSymbol::OsSendMesg, 57),
            (HostBindingSymbol::OsSetEventMesg, 23),
            (HostBindingSymbol::OsSiDeviceBusy, 6),
            (HostBindingSymbol::OsSetTimer, 75),
            (HostBindingSymbol::OsSpTaskYielded, 19),
            (HostBindingSymbol::OsStartThread, 15),
        ];
        for (symbol, width) in duplicate {
            let vram = addresses[symbol];
            let index = ((vram - base) / 4) as usize;
            let copy = words[index..index + width].to_vec();
            // Pad with a clear gap so the copy is a standalone routine and never
            // adjacent to another, then append it.
            words.extend(std::iter::repeat_n(0u32, 8));
            words.extend(copy);
            words.extend(std::iter::repeat_n(0u32, 8));
        }

        // World Tour external table. Provenance-tagged; the addresses mirror the
        // WCWvsNWOWorldTourRecomp symbol dump's structure (recognizer addresses
        // for this synthetic ROM stand in for WT's concrete VRAMs).
        let mut external = ExternalSymbolTable::new(
            "aki-recomp/refs/WCWvsNWOWorldTourRecomp/WCWSyms/dump.toml",
        );
        for symbol in WM_BLOCK_RUNTIME_HOST_SYMBOLS {
            external.addresses.insert(symbol, addresses[&symbol]);
        }

        let resolved =
            discover_wm_block_runtime_host_bindings_with_external_reference(&words, base, &external)
                .unwrap();

        // 15/15.
        assert_eq!(resolved.len(), 15, "World Tour must reach 15/15");
        for binding in &resolved {
            assert_eq!(
                binding.vram, addresses[&binding.symbol],
                "resolved address for {:?}",
                binding.symbol
            );
        }

        // Provenance breakdown.
        let by_recognizer: Vec<_> = resolved
            .iter()
            .filter(|b| b.provenance == ResolutionProvenance::ByRecognizer)
            .map(|b| b.symbol)
            .collect();
        let agreement: Vec<_> = resolved
            .iter()
            .filter(|b| {
                matches!(
                    b.provenance,
                    ResolutionProvenance::ByRecognizerConfirmedByExternal { .. }
                )
            })
            .map(|b| b.symbol)
            .collect();
        let validated: Vec<_> = resolved
            .iter()
            .filter(|b| {
                matches!(
                    b.provenance,
                    ResolutionProvenance::ExternalReferenceValidated { .. }
                )
            })
            .map(|b| b.symbol)
            .collect();

        // Every recognizer-resolved role has an external entry too, so all
        // recognizer resolutions land as AGREEMENT (confirmed-by-external), and
        // there are no bare ByRecognizer rows in this all-covered table.
        assert!(
            by_recognizer.is_empty(),
            "every recognizer row was corroborated: {by_recognizer:?}"
        );

        // AGREEMENT: the seven roles the recognizer still resolves in the
        // World-Tour-shaped image all match their external address exactly. That
        // set contains the two proof roles (osEPiStartDma, osSetThreadPri) whose
        // already-working recognizers give the soundness proof, the two kept
        // prerequisites (osCreateMesgQueue, osSpTaskLoad), and the three derived
        // roles those prerequisites unlock (osRecvMesg, osSpTaskStartGo,
        // osSpTaskYield).
        assert!(
            agreement.contains(&HostBindingSymbol::OsEPiStartDma),
            "osEPiStartDma must show recognizer==external agreement"
        );
        assert!(
            agreement.contains(&HostBindingSymbol::OsSetThreadPri),
            "osSetThreadPri must show recognizer==external agreement"
        );
        assert_eq!(agreement.len(), 8, "agreement roles: {agreement:?}");

        // The remaining eight roles (the ones made recognizer-ambiguous) are
        // bound from the shape-validated external address.
        assert_eq!(validated.len(), 7, "validated roles: {validated:?}");
        assert!(validated.contains(&HostBindingSymbol::OsSetTimer));
        assert!(validated.contains(&HostBindingSymbol::OsSpTaskYielded));
        assert!(validated.contains(&HostBindingSymbol::OsCreateThread));

        // Agreement + validated cover all fifteen.
        assert_eq!(agreement.len() + validated.len(), 15);

        // Provenance stays honest about the source on every external row.
        for binding in &resolved {
            if let ResolutionProvenance::ExternalReferenceValidated { source }
            | ResolutionProvenance::ByRecognizerConfirmedByExternal { source } =
                &binding.provenance
            {
                assert_eq!(source, &external.source);
            }
        }
    }

    /// NEGATIVE (agreement): an external address that disagrees with a
    /// recognizer that fired is a hard error -- never silently preferred.
    #[test]
    fn disagreeing_external_address_is_a_hard_error() {
        let (words, base, addresses) = wm_block_15_image();
        // osEPiStartDma resolves by recognizer in the untouched image. Point the
        // external table at a different (wrong) address for it.
        let recognizer = addresses[&HostBindingSymbol::OsEPiStartDma];
        let wrong = recognizer + 0x40;
        let external = ExternalSymbolTable::new("test/disagreement")
            .with(HostBindingSymbol::OsEPiStartDma, wrong);

        let error =
            discover_wm_block_runtime_host_bindings_with_external_reference(&words, base, &external)
                .unwrap_err();
        assert_eq!(
            error,
            HostBindingDiscoveryError::ExternalReferenceDisagreement {
                symbol: HostBindingSymbol::OsEPiStartDma,
                recognizer,
                external: wrong,
            }
        );
    }

    /// NEGATIVE (shape-sanity): an external address for an unresolved role that
    /// points at bytes not shaped like that role fails validation and is
    /// rejected -- proving the fallback is validated, not blind trust.
    #[test]
    fn external_address_at_wrong_shape_is_rejected() {
        let (mut words, base, addresses) = wm_block_15_image();

        // Corrupt the osSetTimer prologue so the recognizer resolves nothing for
        // it (Absent), forcing the external-validation path with no recognizer
        // to agree or disagree with.
        let timer = addresses[&HostBindingSymbol::OsSetTimer];
        let timer_index = ((timer - base) / 4) as usize;
        words[timer_index] = 0; // was the `addiu sp, sp, -frame` prologue

        // Point the external osSetTimer entry at a location that is NOT a timer
        // routine -- reuse the osSiDeviceBusy body address, which has a totally
        // different shape (no negative stack-frame prologue).
        let not_a_timer = addresses[&HostBindingSymbol::OsSiDeviceBusy];
        let external = ExternalSymbolTable::new("test/wrong-shape")
            .with(HostBindingSymbol::OsSetTimer, not_a_timer);

        let error =
            discover_wm_block_runtime_host_bindings_with_external_reference(&words, base, &external)
                .unwrap_err();
        assert_eq!(
            error,
            HostBindingDiscoveryError::ExternalReferenceShapeMismatch {
                symbol: HostBindingSymbol::OsSetTimer,
                external: not_a_timer,
            }
        );
    }

    /// An empty external table changes nothing: every role still resolves by
    /// recognizer, and every binding carries `ByRecognizer` provenance (never a
    /// spurious external tag). This mirrors the three titles already at 15/15.
    #[test]
    fn empty_external_table_keeps_pure_recognizer_provenance() {
        let (words, base, addresses) = wm_block_15_image();
        let external = ExternalSymbolTable::new("test/empty");
        let resolved =
            discover_wm_block_runtime_host_bindings_with_external_reference(&words, base, &external)
                .unwrap();
        assert_eq!(resolved.len(), 15);
        for binding in &resolved {
            assert_eq!(binding.provenance, ResolutionProvenance::ByRecognizer);
            assert_eq!(binding.vram, addresses[&binding.symbol], "{:?}", binding.symbol);
        }
    }
}

mod standalone_message_bindings {
    use super::*;

    const BASE: u32 = 0x8010_0000;

    fn instruction(opcode: u32, target: u32, source: u32, offset: i16) -> u32 {
        opcode << 26 | source << 21 | target << 16 | u32::from(offset as u16)
    }

    fn lw(target: u32, source: u32, offset: i16) -> u32 {
        instruction(0x23, target, source, offset)
    }

    fn sw(target: u32, source: u32, offset: i16) -> u32 {
        instruction(0x2b, target, source, offset)
    }

    fn addiu(target: u32, source: u32, offset: i16) -> u32 {
        instruction(0x09, target, source, offset)
    }

    fn move_reg(target: u32, source: u32) -> u32 {
        source << 21 | target << 11 | 0x25
    }

    fn call(target: u32) -> u32 {
        0x0c00_0000 | (target >> 2 & 0x03ff_ffff)
    }

    pub(super) fn receive(spill: bool) -> Vec<u32> {
        let mut words = vec![addiu(29, 29, -32), sw(31, 29, 28)];
        if spill {
            words.extend([sw(4, 29, 32), sw(5, 29, 36), sw(6, 29, 40)]);
        } else {
            words.extend([move_reg(17, 4), move_reg(18, 5), move_reg(19, 6)]);
        }
        words.extend([call(BASE + 0x5000), 0]);
        if spill {
            words.extend([lw(17, 29, 32), lw(18, 29, 36), lw(19, 29, 40)]);
        }
        words.extend([
            move_reg(16, 2),
            lw(8, 17, 8),
            instruction(5, 0, 8, 11),
            0,
            instruction(5, 0, 19, 5),
            if spill { 0 } else { move_reg(4, 17) },
            call(BASE + 0x5100),
            move_reg(4, 16),
            instruction(4, 0, 0, 33),
            addiu(2, 0, -1),
            call(BASE + 0x5200),
            if spill { move_reg(4, 17) } else { 0 },
            instruction(4, 0, 0, -12),
            0,
            instruction(4, 0, 18, 7),
            0,
            lw(8, 17, 12),
            lw(9, 17, 20),
            (8 << 16) | (8 << 11) | (2 << 6),
            (8 << 21) | (9 << 16) | (8 << 11) | 0x21,
            lw(8, 8, 0),
            sw(8, 18, 0),
            lw(8, 17, 12),
            lw(9, 17, 16),
            addiu(8, 8, 1),
            (8 << 21) | (9 << 16) | 0x1b,
            (8 << 11) | 0x10,
            sw(8, 17, 12),
            lw(8, 17, 8),
            addiu(8, 8, -1),
            sw(8, 17, 8),
            lw(8, 17, 4),
            lw(8, 8, 0),
            instruction(4, 0, 8, 5),
            0,
            call(BASE + 0x5300),
            addiu(4, 17, 4),
            call(BASE + 0x5400),
            move_reg(4, 2),
            call(BASE + 0x5100),
            move_reg(4, 16),
            move_reg(2, 0),
            lw(31, 29, 28),
            0x03e0_0008,
            addiu(29, 29, 32),
        ]);
        words
    }

    fn outcome(words: &[u32], symbol: HostBindingSymbol) -> HostBindingProbeOutcome {
        probe_wm_block_runtime_host_bindings(words, BASE)
            .into_iter()
            .find_map(|(candidate, outcome)| (candidate == symbol).then_some(outcome))
            .unwrap()
    }

    #[test]
    fn receive_resolves_without_overlay_prerequisites_for_both_abi_layouts() {
        for spill in [false, true] {
            let words = receive(spill);
            assert_eq!(
                outcome(&words, HostBindingSymbol::OsRecvMesg),
                HostBindingProbeOutcome::Resolved { vram: BASE }
            );
            for (before, after) in [
                (sw(8, 18, 0), sw(8, 17, 0)),
                (addiu(8, 8, 1), addiu(8, 8, 2)),
                (addiu(8, 8, -1), addiu(8, 8, 1)),
                (addiu(4, 17, 4), move_reg(4, 17)),
                (move_reg(4, 2), move_reg(4, 0)),
                (move_reg(4, 16), move_reg(4, 0)),
                (addiu(29, 29, 32), 0),
            ] {
                let mut broken = words.clone();
                let index = broken.iter().position(|&word| word == before).unwrap();
                broken[index] = after;
                assert_eq!(
                    outcome(&broken, HostBindingSymbol::OsRecvMesg),
                    HostBindingProbeOutcome::Absent,
                    "mutated receive instruction at word {index}"
                );
            }
        }
    }

    fn legacy_pi(spill: bool, message_reg: u32) -> Vec<u32> {
        let mut words = vec![
            addiu(29, 29, -48),
            instruction(0x0f, 9, 0, -32000),
            lw(9, 9, 16),
            sw(31, 29, 44),
            instruction(5, 0, 9, 3),
            0,
            0,
            addiu(2, 0, -1),
        ];
        let (message, priority, direction, device) = if spill {
            for arg in 4..=7 {
                words.push(sw(arg, 29, 48 + (arg as i16 - 4) * 4));
            }
            for arg in 0..4 {
                words.push(lw(16 + arg, 29, 48 + arg as i16 * 4));
            }
            (16, 17, 18, 19)
        } else {
            (message_reg, 5, 6, 7)
        };
        words.extend([
            instruction(5, 0, direction, 2),
            addiu(8, 0, 12),
            addiu(8, 0, 11),
            instruction(0x29, 8, message, 0),
            instruction(0x28, priority, message, 2),
            instruction(0x28, 0, message, 3),
            lw(8, 29, 72),
            sw(8, message, 4),
            lw(8, 29, 64),
            sw(8, message, 8),
            sw(device, message, 12),
            lw(8, 29, 68),
            sw(8, message, 16),
            call(BASE + 0x6000),
            0,
            lw(31, 29, 44),
            0x03e0_0008,
            addiu(29, 29, 48),
        ]);
        words[6] = instruction(4, 0, 0, (words.len() - 10) as i16);
        words
    }

    fn checked_pi() -> Vec<u32> {
        let mut body = vec![addiu(29, 29, -48), sw(31, 29, 36)];
        for arg in 4..=7 {
            body.push(sw(arg, 29, 48 + 4 * (arg as i16 - 4)));
        }
        body.extend([
            instruction(15, 8, 0, 0x8001u16 as i16),
            lw(8, 8, 4),
            instruction(5, 0, 8, 6),
            0,
            addiu(4, 0, 80),
            call(BASE + 0x1000),
            move_reg(5, 0),
        ]);
        let mut exits = vec![body.len()];
        body.extend([0, addiu(2, 0, -1)]);
        for (index, offset) in [52, 56, 60, 64, 68, 68].into_iter().enumerate() {
            body.push(lw(10, 29, offset));
            match index {
                0 | 1 => body.extend([
                    instruction(4, 0, 10, 10),
                    0,
                    addiu(1, 0, 1),
                    instruction(4, 1, 10, 7),
                    0,
                ]),
                2..=4 => body.extend([
                    instruction(12, 9, 10, if index == 3 { 7 } else { 1 }),
                    instruction(4, 0, 9, 7),
                    0,
                ]),
                _ => body.extend([
                    instruction(4, 0, 10, 6),
                    0,
                    instruction(15, 1, 0, 256),
                    instruction(13, 1, 1, 1),
                    (10 << 21) | (1 << 16) | (1 << 11) | 0x2b,
                    instruction(5, 0, 1, 7),
                    0,
                ]),
            }
            body.extend([
                addiu(4, 0, 81 + index as i16),
                addiu(5, 0, 1),
                call(BASE + 0x1000),
                lw(6, 29, offset),
            ]);
            exits.push(body.len());
            body.extend([0, addiu(2, 0, -1)]);
        }
        body.extend([
            lw(9, 29, 56),
            instruction(5, 0, 9, 2),
            addiu(8, 0, 12),
            addiu(8, 0, 11),
            lw(10, 29, 48),
            instruction(0x29, 8, 10, 0),
            lw(9, 29, 52),
            instruction(0x28, 9, 10, 2),
        ]);
        for (source, field) in [(72, 4), (64, 8), (60, 12), (68, 16)] {
            body.extend([lw(8, 29, source), lw(10, 29, 48), sw(8, 10, field)]);
        }
        body.extend([
            lw(8, 29, 52),
            addiu(1, 0, 1),
            instruction(5, 1, 8, 5),
            0,
            call(BASE + 0x2000),
            0,
            instruction(4, 0, 0, 3),
            0,
            call(BASE + 0x3000),
            0,
        ]);
        for exit in exits {
            body[exit] = instruction(4, 0, 0, (body.len() - exit - 1) as i16);
        }
        body.extend([lw(31, 29, 36), 0x03e0_0008, addiu(29, 29, 48)]);
        body
    }

    #[test]
    fn checked_pi_requires_all_guards_and_request_fields() {
        let body = checked_pi();
        let discover = |words: &[u32]| discover_pi_start_dma_host_binding(words, BASE);
        assert_eq!(
            discover(&body),
            Ok(Some(HostBinding {
                symbol: HostBindingSymbol::OsPiStartDma,
                vram: BASE,
            }))
        );
        for end in 0..body.len() {
            assert_eq!(discover(&body[..end]), Ok(None), "prefix {end}");
        }
        let request = body
            .iter()
            .position(|&w| w == instruction(5, 0, 9, 2))
            .unwrap()
            - 1;
        for (i, &word) in body.iter().enumerate() {
            if word == 0 || (i >= request && !matches!(word >> 26, 0x28 | 0x29 | 0x2b)) {
                continue;
            }
            let mut broken = body.clone();
            broken[i] = 0;
            assert_eq!(discover(&broken), Ok(None), "removed word {i}");
        }
        for (original, replacement) in [
            (instruction(5, 0, 8, 6), instruction(5, 0, 8, 5)),
            (instruction(12, 9, 10, 7), instruction(12, 9, 10, 3)),
            (instruction(15, 1, 0, 256), instruction(15, 1, 0, 128)),
            (lw(8, 29, 68), lw(8, 29, 72)),
            (addiu(8, 0, 11), addiu(8, 0, 12)),
            (addiu(8, 0, 12), addiu(8, 0, 11)),
            (addiu(29, 29, 48), addiu(29, 29, 40)),
        ] {
            let mut broken = body.clone();
            let i = body.iter().position(|&word| word == original).unwrap();
            broken[i] = replacement;
            assert_eq!(discover(&broken), Ok(None), "changed word {i}");
        }
        assert!(matches!(
            discover(&body.repeat(2)),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { .. })
        ));
    }

    fn guard_first_pi() -> Vec<u32> {
        let mut words = legacy_pi(false, 16);
        words[..3].rotate_left(1);
        words[0] = instruction(0x0f, 9, 0, 0x8002u16 as i16);
        words.splice(3..6, [
            sw(16, 29, 40),
            move_reg(16, 4),
            instruction(5, 0, 9, 3),
            sw(31, 29, 44),
        ]);
        words
    }

    fn inline_guard_first_pi() -> Vec<u32> {
        let mut words = guard_first_pi();
        words[5] = instruction(5, 0, 9, 4);
        words.splice(7..9, [addiu(2, 0, -1), 0x03e0_0008, addiu(29, 29, 48)]);
        words
    }

    fn dynamic_pi_backing(words: &[u32]) -> usize {
        use super::super::dynamic::{
            recognize_dynamic_code_generation_host_bindings, DynamicCodeGenerationImage,
        };

        let image = DynamicCodeGenerationImage {
            va_start: BASE,
            words,
            already_bound: &[],
        };
        let result = recognize_dynamic_code_generation_host_bindings(&image).unwrap();
        let binding = result.bindings.iter()
            .find(|b| b.symbol == HostBindingSymbol::OsPiStartDma)
            .unwrap();
        assert_eq!(binding.vram, BASE);
        binding.backing_words as usize
    }

    #[test]
    fn dynamic_guard_first_pi_backing_covers_both_sides_of_the_guard() {
        let mut shared = guard_first_pi();
        let epilogue = BASE + (shared.len() as u32 - 3) * 4;
        shared[7] = 0x0800_0000 | ((epilogue >> 2) & 0x03ff_ffff);
        for mut words in [shared, inline_guard_first_pi(), checked_pi()] {
            let end = words.len();
            words.extend([addiu(8, 0, 1); 96]);
            assert_eq!(dynamic_pi_backing(&words), end);
        }
    }

    #[test]
    fn compact_pi_backing_stops_at_the_compact_window_without_a_final_epilogue() {
        let mut words = inline_guard_first_pi();
        words.truncate(words.len() - 3);
        words.resize(160, 0);
        assert_eq!(dynamic_pi_backing(&words), 96);
        words[120..122].copy_from_slice(&[0x03e0_0008, addiu(29, 29, 48)]);
        assert_eq!(dynamic_pi_backing(&words), 96);
    }

    #[test]
    fn legacy_pi_manager_load_can_precede_the_frame() {
        let words = guard_first_pi();
        let discover = |body: &[u32]| discover_pi_start_dma_host_binding(body, BASE);
        let binding = HostBinding { symbol: HostBindingSymbol::OsPiStartDma, vram: BASE };
        assert_eq!(discover(&words), Ok(Some(binding)));
        assert_eq!(discover(&words[1..]), Ok(None));
        assert_eq!(discover(&words[2..]), Ok(None));

        for (before, after) in [
            (words[0], instruction(0x0f, 9, 0, 0xa460u16 as i16)), // MMIO
            (lw(9, 9, 16), lw(9, 8, 16)), // unrelated pointer
            (lw(9, 9, 16), lw(9, 9, 17)), // misaligned guard
            (move_reg(16, 4), move_reg(9, 4)), // lost guard
            (instruction(5, 0, 9, 3), instruction(5, 0, 8, 3)), // different test
            (addiu(2, 0, -1), addiu(2, 0, 0)),
            (addiu(29, 29, 48), addiu(29, 29, 40)),
            (addiu(8, 0, 11), addiu(8, 0, 15)),
            (addiu(8, 0, 12), addiu(8, 0, 16)),
            (lw(8, 29, 68), lw(8, 29, 72)),
            (sw(7, 16, 12), sw(6, 16, 12)),
        ] {
            let mut broken = words.clone();
            let index = broken.iter().position(|&word| word == before).unwrap();
            broken[index] = after;
            assert_eq!(discover(&broken), Ok(None), "mutated word {index}");
        }

        // An absolute exit linked for a different placement is not a local return.
        let mut displaced = words.clone();
        displaced[7] = 0x0800_0000 | (((BASE + 0x2000) >> 2) & 0x03ff_ffff);
        assert_eq!(discover(&displaced), Ok(None));
        let duplicate = [words.as_slice(), words.as_slice()].concat();
        assert!(matches!(
            discover(&duplicate),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { .. })
        ));
    }

    #[test]
    fn legacy_pi_requires_the_guard_direction_and_o32_message_fields() {
        let symbol = HostBindingSymbol::OsPiStartDma;
        assert!(!WM_BLOCK_RUNTIME_HOST_SYMBOLS.contains(&symbol));
        assert_eq!(discover_pi_start_dma_host_binding(&[], BASE), Ok(None));
        for spill in [false, true] {
            let words = legacy_pi(spill, 4);
            assert_eq!(
                discover_pi_start_dma_host_binding(&words, BASE),
                Ok(Some(HostBinding { symbol, vram: BASE }))
            );
            // Omitting the optional `hdr.status = 0` store (some libultra builds
            // leave status for the PI manager) is accepted, while storing a
            // non-zero status byte is still rejected.
            let status_store = instruction(0x28, 0, if spill { 16 } else { 4 }, 3);
            let mut without_status = words.clone();
            let status_idx = without_status
                .iter()
                .position(|&word| word == status_store)
                .unwrap();
            without_status[status_idx] = 0;
            assert_eq!(
                discover_pi_start_dma_host_binding(&without_status, BASE),
                Ok(Some(HostBinding { symbol, vram: BASE })),
                "omitting optional hdr.status zero store must still match"
            );
            for (before, after) in [
                (addiu(2, 0, -1), addiu(2, 0, 0)),
                (addiu(8, 0, 11), addiu(8, 0, 15)),
                (addiu(8, 0, 12), addiu(8, 0, 16)),
                (lw(8, 29, 68), lw(8, 29, 72)),
                (
                    status_store,
                    instruction(0x28, 8, if spill { 16 } else { 4 }, 3),
                ),
                // `ori $v0, $zero, 0xffff` zero-extends to 65535, not -1.
                (addiu(2, 0, -1), instruction(0x0d, 2, 0, -1)),
            ] {
                let mut broken = words.clone();
                let index = broken.iter().position(|&word| word == before).unwrap();
                broken[index] = after;
                assert_eq!(
                    discover_pi_start_dma_host_binding(&broken, BASE),
                    Ok(None),
                    "mutated legacy PI instruction at word {index}"
                );
            }
            let duplicate = BASE + words.len() as u32 * 4;
            let double = [words.as_slice(), words.as_slice()].concat();
            assert_eq!(
                discover_pi_start_dma_host_binding(&double, BASE),
                Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                    symbol,
                    candidates: vec![BASE, duplicate],
                })
            );
        }
    }

    #[test]
    fn variable_length_recognizers_match_at_exact_image_tail() {
        let base = 0x8000_0000u32;
        let probe_symbol = |words: &[u32], symbol: HostBindingSymbol| {
            probe_wm_block_runtime_host_bindings(words, base)
                .into_iter()
                .find(|(candidate, _)| *candidate == symbol)
                .map(|(_, outcome)| outcome)
                .expect("symbol present in probe outcomes")
        };

        // 1. osCreateMesgQueue (9 words inside 12-word max window): must resolve
        // to the exact tail entry (`base + 20`), not `entry - 12 bytes` (`base + 8`,
        // 3 words into preceding filler) as `windows(12)` would.
        let create_prefix = 5usize;
        let mut create_img = vec![0u32; create_prefix];
        create_img.extend([
            0x3c02_8123,
            0x2442_4560,
            0xac82_0000,
            0xac82_0004,
            0xac80_0008,
            0xac80_000c,
            0xac86_0010,
            0x03e0_0008,
            0xac85_0014,
        ]);
        let create_vram = base + create_prefix as u32 * 4;
        assert_eq!(
            probe_symbol(&create_img, HostBindingSymbol::OsCreateMesgQueue),
            HostBindingProbeOutcome::Resolved { vram: create_vram }
        );

        // 2. osEPiStartDma (15 words inside 26-word max window, 0 trailing slack).
        let epi_prefix = 4usize;
        let mut epi_img = vec![0u32; epi_prefix];
        epi_img.extend([
            0x3c02_8123,
            0x8c42_4560,
            0x27bd_ffe8,
            0xafb0_0010,
            0x00a0_8021,
            0x1440_0003,
            0xafbf_0014,
            0x0800_1234,
            0x2402_ffff,
            0x14c0_0003,
            0xae04_0014,
            0x0800_1235,
            0x2402_000f,
            0x2402_0010,
            0xa602_0000,
        ]);
        let epi_vram = base + epi_prefix as u32 * 4;
        assert_eq!(
            probe_symbol(&epi_img, HostBindingSymbol::OsEPiStartDma),
            HostBindingProbeOutcome::Resolved { vram: epi_vram }
        );

        // 3. osSendMesg (57 words inside 83-word max window, 0 trailing slack).
        let send_prefix = 4usize;
        let mut send_img = vec![0u32; send_prefix + 57];
        let send_vram = base + send_prefix as u32 * 4;
        let send_words = &mut send_img[send_prefix..];
        send_words[0] = 0x27bd_ffd0;
        send_words[2] = 0x0080_8021;
        send_words[4] = 0x00a0_a821;
        send_words[6] = 0x00c0_9021;
        send_words[10] = jal(send_vram + 40, base + 0x1000);
        send_words[12] = 0x8e03_0008;
        send_words[13] = 0x8e04_0010;
        send_words[14] = 0x0064_182a;
        send_words[34] = 0x8e03_000c;
        send_words[35] = 0x8e04_0008;
        send_words[36] = 0x8e02_0010;
        send_words[37] = 0x0064_1821;
        send_words[38] = 0x0062_001a;
        send_words[48] = 0x0000_1010;
        send_words[49] = 0x8e03_0014;
        send_words[50] = 0x0002_1080;
        send_words[51] = 0x0043_1021;
        send_words[52] = 0xac55_0000;
        send_words[53] = 0x8e02_0008;
        send_words[55] = 0x2442_0001;
        send_words[56] = 0xae02_0008;
        assert_eq!(
            probe_symbol(&send_img, HostBindingSymbol::OsSendMesg),
            HostBindingProbeOutcome::Resolved { vram: send_vram }
        );

        // 4. osSetEventMesg (23 words inside 48-word max window, 0 trailing slack).
        let event_prefix = 4usize;
        let mut event_img = vec![0u32; event_prefix + 23];
        let event_vram = base + event_prefix as u32 * 4;
        event_img[event_prefix..].copy_from_slice(&[
            0x27bd_ffe0,
            0xafb0_0010,
            0x0080_8021,
            0xafb1_0014,
            0x00a0_8821,
            0xafb2_0018,
            0xafbf_001c,
            jal(event_vram + 7 * 4, base + 0x1000),
            0x00c0_9021,
            0x0010_80c0,
            0x3c03_8123,
            0x2463_df30,
            0x0203_8021,
            0x0040_2021,
            0xae11_0000,
            jal(event_vram + 15 * 4, base + 0x1040),
            0xae12_0004,
            0x8fbf_001c,
            0x8fb2_0018,
            0x8fb1_0014,
            0x8fb0_0010,
            0x03e0_0008,
            0x27bd_0020,
        ]);
        assert_eq!(
            probe_symbol(&event_img, HostBindingSymbol::OsSetEventMesg),
            HostBindingProbeOutcome::Resolved { vram: event_vram }
        );

        // 5. osStartThread (15 words inside 84-word max window, 0 trailing slack).
        let start_prefix = 4usize;
        let mut start_img = vec![0u32; start_prefix + 15];
        let start_vram = base + start_prefix as u32 * 4;
        let start_words = &mut start_img[start_prefix..];
        start_words[0] = 0x27bd_ffe0;
        start_words[2] = 0x0080_8021;
        start_words[5] = jal(start_vram + 5 * 4, base + 0x1000);
        start_words[7] = 0x9603_0010;
        start_words[9] = 0x2402_0001;
        start_words[10] = 0x1062_0008;
        start_words[11] = 0x2402_0008;
        start_words[12] = 0x1462_001e;
        start_words[13] = 0x2402_0002;
        start_words[14] = 0xa602_0010;
        assert_eq!(
            probe_symbol(&start_img, HostBindingSymbol::OsStartThread),
            HostBindingProbeOutcome::Resolved { vram: start_vram }
        );

        // 6. osSetTimer (75 words inside 100-word max window, 0 trailing slack):
        // verified on both `discover_timer_host_bindings` and `probe`.
        let timer_prefix = 4usize;
        let mut timer_img = vec![0u32; timer_prefix + 75];
        let timer_vram = base + timer_prefix as u32 * 4;
        let timer_words = &mut timer_img[timer_prefix..];
        timer_words[0] = 0x27bd_ffe0;
        timer_words[1] = 0x8fa2_0030;
        timer_words[2] = 0x8fa3_0034;
        timer_words[4] = 0x0080_8021;
        timer_words[8] = 0xae00_0000;
        timer_words[9] = 0xae00_0004;
        timer_words[10] = 0xae06_0010;
        timer_words[11] = 0xae07_0014;
        timer_words[12] = 0xae02_0008;
        timer_words[13] = 0xae03_000c;
        timer_words[14] = 0x8fa4_0038;
        timer_words[15] = 0x8fa5_003c;
        timer_words[17] = 0xae04_0018;
        timer_words[19] = 0xae04_0018;
        timer_words[20] = 0xae02_0010;
        timer_words[21] = 0xae03_0014;
        timer_words[22] = 0xae04_0018;
        timer_words[23] = jal(timer_vram + 23 * 4, base + 0x1900);
        timer_words[24] = 0xae05_001c;
        timer_words[30] = jal(timer_vram + 30 * 4, base + 0x1910);
        timer_words[58] = jal(timer_vram + 58 * 4, base + 0x1920);
        timer_words[59] = 0x0200_2021;
        timer_words[64] = jal(timer_vram + 64 * 4, base + 0x1930);
        timer_words[66] = jal(timer_vram + 66 * 4, base + 0x1940);
        timer_words[68] = 0x0000_1021;
        timer_words[73] = 0x03e0_0008;
        timer_words[74] = 0x27bd_0020;
        assert_eq!(
            discover_timer_host_bindings(&timer_img, base),
            Ok(vec![HostBinding {
                symbol: HostBindingSymbol::OsSetTimer,
                vram: timer_vram,
            }])
        );
        assert_eq!(
            probe_symbol(&timer_img, HostBindingSymbol::OsSetTimer),
            HostBindingProbeOutcome::Resolved { vram: timer_vram }
        );

        // 7. End-to-end `discover_overlay_loader_host_bindings` with a
        // variable-length role (`osStartThread`, 15 words inside an 84-word max
        // window) placed at the exact image tail with zero trailing padding.
        let mut overlay_img = vec![0u32; 300];
        let ov_create_idx = 4usize;
        let ov_epi_idx = 20usize;
        let ov_recv_idx = 40usize;
        let ov_loader_idx = 50usize;
        let ov_send_idx = 90usize;
        let ov_create_thread_idx = 160usize;
        let ov_set_event_idx = 210usize;
        let ov_get_pri_idx = 240usize;
        let ov_set_pri_idx = 250usize;
        let ov_start_thread_idx = 285usize; // 285 + 15 == 300 (exact tail!)
        let ov_create = base + ov_create_idx as u32 * 4;
        let ov_epi = base + ov_epi_idx as u32 * 4;
        let ov_recv = base + ov_recv_idx as u32 * 4;
        let ov_send = base + ov_send_idx as u32 * 4;
        let ov_create_thread = base + ov_create_thread_idx as u32 * 4;
        let ov_set_event = base + ov_set_event_idx as u32 * 4;
        let ov_get_pri = base + ov_get_pri_idx as u32 * 4;
        let ov_set_pri = base + ov_set_pri_idx as u32 * 4;
        let ov_start_thread = base + ov_start_thread_idx as u32 * 4;
        overlay_img[ov_create_idx..ov_create_idx + 9].copy_from_slice(&create_img[create_prefix..]);
        overlay_img[ov_epi_idx..ov_epi_idx + 15].copy_from_slice(&epi_img[epi_prefix..]);
        overlay_img[ov_loader_idx] = jal(base + ov_loader_idx as u32 * 4, ov_create);
        overlay_img[ov_loader_idx + 4] = jal(base + (ov_loader_idx + 4) as u32 * 4, ov_epi);
        overlay_img[ov_loader_idx + 6] = 0x27a4_0010;
        overlay_img[ov_loader_idx + 7] = 0x27a5_002c;
        overlay_img[ov_loader_idx + 8] = jal(base + (ov_loader_idx + 8) as u32 * 4, ov_recv);
        overlay_img[ov_loader_idx + 9] = 0x2406_0001;
        overlay_img[ov_send_idx..ov_send_idx + 57].copy_from_slice(&send_img[send_prefix..]);
        overlay_img[ov_create_thread_idx..ov_create_thread_idx + 42]
            .copy_from_slice(&create_thread_fixture(ov_create_thread));
        overlay_img[ov_set_event_idx..ov_set_event_idx + 23]
            .copy_from_slice(&event_img[event_prefix..]);
        overlay_img[ov_get_pri_idx..ov_get_pri_idx + 6].copy_from_slice(&[
            0x1480_0003,
            0,
            0x3c04_8123,
            0x8c84_4560,
            0x03e0_0008,
            0x8c82_0004,
        ]);
        let pri = &mut overlay_img[ov_set_pri_idx..ov_set_pri_idx + 20];
        pri[0] = 0x27bd_ffe0;
        pri[2] = 0x0080_8021;
        pri[4] = 0x00a0_8821;
        pri[6] = jal(ov_set_pri + 6 * 4, base + 0x1000);
        pri[8] = 0x1600_0003;
        pri[9] = 0x0040_9021;
        pri[10] = 0x3c10_8123;
        pri[11] = 0x8e10_4560;
        pri[12] = 0x8e02_0004;
        pri[13] = 0x1051_001c;
        pri[15] = 0x3c02_8123;
        pri[16] = 0x8c42_4560;
        pri[17] = 0x1202_000b;
        pri[18] = 0xae11_0004;
        overlay_img[ov_start_thread_idx..ov_start_thread_idx + 15]
            .copy_from_slice(&start_img[start_prefix..]);
        let overlay_bindings = discover_overlay_loader_host_bindings(&overlay_img, base).unwrap();
        assert!(overlay_bindings.contains(&HostBinding {
            symbol: HostBindingSymbol::OsStartThread,
            vram: ov_start_thread,
        }));
        assert!(overlay_bindings.contains(&HostBinding {
            symbol: HostBindingSymbol::OsSendMesg,
            vram: ov_send,
        }));
        assert!(overlay_bindings.contains(&HostBinding {
            symbol: HostBindingSymbol::OsSetEventMesg,
            vram: ov_set_event,
        }));
        assert!(overlay_bindings.contains(&HostBinding {
            symbol: HostBindingSymbol::OsGetThreadPri,
            vram: ov_get_pri,
        }));
    }

    #[test]
    fn register_resident_sp_task_load_requires_helper_proof_without_panicking() {
        let base = 0x8000_0000u32;
        let build_reg_load = |busy_branch: u32, busy_target: u32| {
            let mut load_words = vec![0u32; 131];
            load_words[0] = 0x27bd_ffe0;
            load_words[2] = 0x0080_8021;
            load_words[6] = 0x0220_2821;
            load_words[8] = jal(base + 8 * 4, base + 0x1700);
            load_words[9] = 0x2406_0040;
            load_words[68] = 0x3042_0001;
            load_words[69] = 0x1040_0019;
            load_words[79] = 0x8e02_0004;
            load_words[80] = 0x2403_fffe;
            load_words[81] = 0x0043_1024;
            load_words[82] = 0xae02_0004;
            load_words[85] = 0x3042_0004;
            load_words[86] = 0x1040_0008;
            load_words[88] = 0x8e02_0038;
            load_words[94] = 0x0220_2021;
            load_words[95] = jal(base + 95 * 4, base + 0x1710);
            load_words[96] = 0x2405_0040;
            load_words[97] = jal(base + 97 * 4, base + 0x1800);
            load_words[98] = 0x2404_2b00;
            load_words[100] = 0x3c04_0400;
            load_words[101] = jal(base + 101 * 4, base + 0x1810);
            load_words[102] = 0x3484_1000;
            load_words[106] = 0x2404_0001;
            load_words[107] = 0x3c05_0400;
            load_words[108] = 0x34a5_0fc0;
            load_words[110] = jal(base + 110 * 4, base + 0x1820);
            load_words[111] = 0x2407_0040;
            load_words[114] = jal(base + 114 * 4, busy_target);
            load_words[116] = busy_branch;
            load_words[119] = 0x8e26_0008;
            load_words[120] = 0x8e27_000c;
            load_words[121] = 0x3c05_0400;
            load_words[122] = jal(base + 122 * 4, base + 0x1820);
            load_words[123] = 0x34a5_1000;
            load_words[129] = 0x03e0_0008;
            load_words[130] = 0x27bd_0020;
            load_words
        };

        let valid = build_reg_load(0x1440_fffd, base + 0x1830);
        assert!(is_sp_task_load(&valid));
        assert_eq!(
            extract_sp_task_load_helpers(&valid),
            Some((
                (base + 0x1830) >> 2 & 0x03ff_ffff,
                (base + 0x1800) >> 2 & 0x03ff_ffff,
            ))
        );

        // Missing v0/zero branch after jal at word 114 previously passed
        // `is_sp_task_load_register_resident` and panicked in
        // `extract_sp_task_load_helpers(...).expect(...)`.
        let without_busy_branch = build_reg_load(0, base + 0x1830);
        // Busy helper aliasing set_status (0x1800) or DMA (0x1820).
        let busy_aliases_status = build_reg_load(0x1440_fffd, base + 0x1800);
        let busy_aliases_dma = build_reg_load(0x1440_fffd, base + 0x1820);
        // Another jal between word 114 and the v0/zero branch at word 116.
        let mut interrupted_by_jal = build_reg_load(0x1440_fffd, base + 0x1830);
        interrupted_by_jal[115] = jal(base + 115 * 4, base + 0x1900);

        for (label, broken) in [
            ("without busy branch", without_busy_branch),
            ("busy aliases set_status", busy_aliases_status),
            ("busy aliases dma", busy_aliases_dma),
            ("interrupted by jal before branch", interrupted_by_jal),
        ] {
            assert!(!is_sp_task_load(&broken), "unexpectedly matched: {label}");
            assert_eq!(
                extract_sp_task_load_helpers(&broken),
                None,
                "unexpected helpers for: {label}"
            );
            assert_eq!(
                discover_rsp_task_host_bindings(&broken, base),
                Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                    symbol: HostBindingSymbol::OsSpTaskLoad,
                    candidates: Vec::new(),
                }),
                "discover_rsp_task_host_bindings failed unexpectedly for: {label}"
            );
            let probe = probe_wm_block_runtime_host_bindings(&broken, base);
            assert!(
                probe
                    .iter()
                    .any(|(s, o)| *s == HostBindingSymbol::OsSpTaskLoad
                        && *o == HostBindingProbeOutcome::Absent),
                "probe did not report OsSpTaskLoad absent for: {label}"
            );
            let ext = discover_wm_block_runtime_host_bindings_with_external_reference(
                &broken,
                base,
                &ExternalSymbolTable::new("test"),
            )
            .expect("external reference scan must not panic or error on absent load");
            assert!(
                !ext.iter()
                    .any(|b| b.symbol == HostBindingSymbol::OsSpTaskLoad),
                "external reference bound broken load for: {label}"
            );
        }
    }

    #[test]
    fn sp_task_start_go_requires_uninterrupted_backward_busy_poll_targeting_busy_call() {
        let base = 0x8000_0000u32;
        let busy_vram = base + 0x1830;
        let status_vram = base + 0x1800;
        let other_vram = base + 0x1900;
        let busy = jal_field(jal(base, busy_vram)).unwrap();
        let set_status = jal_field(jal(base, status_vram)).unwrap();

        // Standard compact form: `jal busy; nop; bne v0, zero, -3 (-> idx 2)`.
        let compact = [
            0x27bd_ffe8,
            0xafbf_0010,
            jal(base + 2 * 4, busy_vram),
            0,
            0x1440_fffd, // bne $v0, $zero, -3 -> idx 2
            0,
            jal(base + 6 * 4, status_vram),
            0x2404_0125,
            0x8fbf_0010,
            0x03e0_0008,
            0x27bd_0018,
        ];
        assert!(is_sp_task_start_go(&compact, busy, set_status));

        // Swapped operands (`bne $zero, $v0, -3`) and branch-likely (`bnel`).
        let mut swapped = compact;
        swapped[4] = 0x1402_fffd;
        assert!(is_sp_task_start_go(&swapped, busy, set_status));
        let mut likely = compact;
        likely[4] = 0x5440_fffd;
        assert!(is_sp_task_start_go(&likely, busy, set_status));

        // Guard-plus-loop form (`jal busy; sw; beq v0, zero, +5; nop; jal busy; nop; bne v0, zero, -3`).
        let guarded_loop = [
            0x27bd_ffe8,
            0xafbf_0014,
            jal(base + 2 * 4, busy_vram),
            0xafa4_0018,
            0x1040_0005, // beq $v0, $zero, +5 -> idx 10
            0,
            jal(base + 6 * 4, busy_vram),
            0,
            0x1440_fffd, // bne $v0, $zero, -3 -> idx 6
            0,
            jal(base + 10 * 4, status_vram),
            0x2404_0125,
            0x8fbf_0014,
            0x27bd_0018,
            0x03e0_0008,
            0,
        ];
        assert!(is_sp_task_start_go(&guarded_loop, busy, set_status));

        // Negative 1: forward branch `bne $v0, $zero, +1`.
        let mut forward = compact;
        forward[4] = 0x1440_0001;
        assert!(!is_sp_task_start_go(&forward, busy, set_status));

        // Negative 2: backward branch missing `jal busy` (`-4` -> idx 1, `-2` -> idx 3).
        let mut off_by_one_back = compact;
        off_by_one_back[4] = 0x1440_fffc;
        assert!(!is_sp_task_start_go(&off_by_one_back, busy, set_status));
        let mut off_by_one_fwd = compact;
        off_by_one_fwd[4] = 0x1440_fffe;
        assert!(!is_sp_task_start_go(&off_by_one_fwd, busy, set_status));

        // Negative 3: bare `beq $v0, $zero, +2` without a backward retry loop.
        let mut bare_beqz = compact;
        bare_beqz[4] = 0x1040_0002;
        assert!(!is_sp_task_start_go(&bare_beqz, busy, set_status));

        // Negative 4: intervening non-busy `jal` resets `pending_busy` before `bne`.
        let interrupted_call = [
            0x27bd_ffe8,
            0xafbf_0010,
            jal(base + 2 * 4, busy_vram),
            0,
            jal(base + 4 * 4, other_vram),
            0,
            0x1440_fffb, // bne $v0, $zero, -5 -> idx 2 (stale after other_vram clobbered $v0)
            0,
            jal(base + 8 * 4, status_vram),
            0x2404_0125,
            0x8fbf_0010,
            0x03e0_0008,
            0x27bd_0018,
        ];
        assert!(!is_sp_task_start_go(&interrupted_call, busy, set_status));

        // Negative 5: `$v0` overwritten between `jal busy` delay slot and `bne`.
        let clobbered_v0 = [
            0x27bd_ffe8,
            0xafbf_0010,
            jal(base + 2 * 4, busy_vram),
            0,
            0x2402_0001, // addiu $v0, $zero, 1
            0x1440_fffc, // bne $v0, $zero, -4 -> idx 2
            0,
            jal(base + 7 * 4, status_vram),
            0x2404_0125,
            0x8fbf_0010,
            0x03e0_0008,
            0x27bd_0018,
        ];
        assert!(!is_sp_task_start_go(&clobbered_v0, busy, set_status));

        // Negative 6: branch placed inside the `jal busy` delay slot cannot
        // observe the call's `$v0` return value.
        let mut branch_in_delay_slot = compact;
        branch_in_delay_slot[3] = 0x1440_fffe; // bne $v0, $zero, -2 -> idx 2
        branch_in_delay_slot[4] = 0;
        assert!(!is_sp_task_start_go(
            &branch_in_delay_slot,
            busy,
            set_status
        ));

        // Negative 7: indirect `jalr` between `jal busy` and `bne` also resets
        // `pending_busy`.
        let interrupted_jalr = [
            0x27bd_ffe8,
            0xafbf_0010,
            jal(base + 2 * 4, busy_vram),
            0,
            0x0320_f809, // jalr $ra, $t9
            0,
            0x1440_fffb, // bne $v0, $zero, -5 -> idx 2
            0,
            jal(base + 8 * 4, status_vram),
            0x2404_0125,
            0x8fbf_0010,
            0x03e0_0008,
            0x27bd_0018,
        ];
        assert!(!is_sp_task_start_go(&interrupted_jalr, busy, set_status));
    }
}
mod os_create_thread_forward_cfg_and_window {
    use super::*;

    const BASE: u32 = 0x8004_0000;

    fn i_type(opcode: u32, rt: u32, rs: u32, imm: i16) -> u32 {
        (opcode << 26) | (rs << 21) | (rt << 16) | u32::from(imm as u16)
    }

    fn r_type(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
    }

    fn addiu(rt: u32, rs: u32, imm: i16) -> u32 {
        i_type(0x09, rt, rs, imm)
    }

    fn ori(rt: u32, rs: u32, imm: u16) -> u32 {
        i_type(0x0d, rt, rs, imm as i16)
    }

    fn lui(rt: u32, imm: u16) -> u32 {
        i_type(0x0f, rt, 0, imm as i16)
    }

    fn lw(rt: u32, base: u32, offset: i16) -> u32 {
        i_type(0x23, rt, base, offset)
    }

    fn sw(rt: u32, base: u32, offset: i16) -> u32 {
        i_type(0x2b, rt, base, offset)
    }

    fn sh(rt: u32, base: u32, offset: i16) -> u32 {
        i_type(0x29, rt, base, offset)
    }

    fn bgez(rs: u32, offset: i16) -> u32 {
        i_type(0x01, 0x01, rs, offset)
    }

    fn bgezl(rs: u32, offset: i16) -> u32 {
        i_type(0x01, 0x03, rs, offset)
    }

    fn bltz(rs: u32, offset: i16) -> u32 {
        i_type(0x01, 0x00, rs, offset)
    }

    fn beq(rs: u32, rt: u32, offset: i16) -> u32 {
        i_type(0x04, rt, rs, offset)
    }

    fn bne(rs: u32, rt: u32, offset: i16) -> u32 {
        i_type(0x05, rt, rs, offset)
    }

    fn beql(rs: u32, rt: u32, offset: i16) -> u32 {
        i_type(0x14, rt, rs, offset)
    }

    fn addu(rd: u32, rs: u32, rt: u32) -> u32 {
        r_type(rs, rt, rd, 0, 0x21)
    }

    fn subu(rd: u32, rs: u32, rt: u32) -> u32 {
        r_type(rs, rt, rd, 0, 0x23)
    }

    fn sra(rd: u32, rt: u32, sa: u32) -> u32 {
        r_type(0, rt, rd, sa, 0x03)
    }

    const JR_RA: u32 = 0x03e0_0008;

    fn jal_at(pc: u32, target: u32) -> u32 {
        assert_eq!((pc + 4) & 0xf000_0000, target & 0xf000_0000);
        0x0c00_0000 | ((target >> 2) & 0x03ff_ffff)
    }

    const INITIAL_ID_STORE_INDEX: usize = 4;
    const FORWARD_BGEZ_INDEX: usize = 33;

    /// Synthetic `osCreateThread` with a forward `bgez $a1, +5` guarding a
    /// negative-ID adjustment block before `__osDisableInt`.
    fn forward_branched_create_thread(entry_pc: u32) -> Vec<u32> {
        let words = vec![
            addiu(29, 29, -24),    // 0: frame = 24 (sp arg @ 0x28, pri @ 0x2c)
            sw(31, 29, 20),        // 1: sw $ra, 0x14($sp)
            sw(16, 29, 16),        // 2: sw $s0, 0x10($sp)
            addu(16, 4, 0),        // 3: move $s0, $a0
            sw(5, 4, 0x14),        // 4: sw $a1, 0x14($a0) (t->id = id)
            sw(0, 4, 0x00),        // 5: sw $zero, 0x00($a0)
            sw(0, 4, 0x08),        // 6: sw $zero, 0x08($a0)
            lw(8, 29, 0x2c),       // 7: lw $t0, 0x2c($sp) (pri)
            sw(8, 4, 0x04),        // 8: sw $t0, 0x04($a0)
            addiu(2, 0, 1),        // 9: addiu $v0, $zero, 1
            sh(2, 4, 0x10),        // 10: sh $v0, 0x10($a0)
            sw(0, 4, 0x18),        // 11: sw $zero, 0x18($a0)
            sw(6, 4, 0x11c),       // 12: sw $a2, 0x11c($a0)
            sra(10, 7, 31),        // 13: sra $t2, $a3, 31
            sw(10, 4, 0x38),       // 14: sw $t2, 0x38($a0)
            sw(7, 4, 0x3c),        // 15: sw $a3, 0x3c($a0)
            lw(12, 29, 0x28),      // 16: lw $t4, 0x28($sp) (stack arg)
            addiu(12, 12, -16),    // 17: addiu $t4, $t4, -16
            sra(13, 12, 31),       // 18: sra $t5, $t4, 31
            sw(13, 4, 0xf0),       // 19: sw $t5, 0xf0($a0)
            sw(12, 4, 0xf4),       // 20: sw $t4, 0xf4($a0)
            lui(14, 0x8004),       // 21: lui $t6, 0x8004
            addiu(14, 14, 0x2340), // 22: addiu $t6, $t6, 0x2340
            sra(15, 14, 31),       // 23: sra $t7, $t6, 31
            sw(15, 4, 0x100),      // 24: sw $t7, 0x100($a0)
            sw(14, 4, 0x104),      // 25: sw $t6, 0x104($a0)
            ori(24, 0, 0xff03),    // 26: ori $t8, $zero, 0xff03
            sw(24, 4, 0x118),      // 27: sw $t8, 0x118($a0)
            lui(25, 0x0100),       // 28: lui $t9, 0x0100
            ori(25, 25, 0x0800),   // 29: ori $t9, $t9, 0x0800
            sw(25, 4, 0x128),      // 30: sw $t9, 0x128($a0)
            addiu(3, 0, 0x3f),     // 31: addiu $v1, $zero, 0x3f
            sw(3, 4, 0x12c),       // 32: sw $v1, 0x12c($a0)
            bgez(5, 5),            // 33: bgez $a1, +5 -> word 39
            sh(0, 4, 0x12),        // 34: delay slot: sh $zero, 0x12($a0)
            subu(9, 0, 5),         // 35: fallthrough: subu $t1, $zero, $a1
            sw(9, 4, 0x14),        // 36: fallthrough: sw $t1, 0x14($a0)
            ori(11, 24, 0x0004),   // 37: fallthrough: ori $t3, $t8, 4
            sw(11, 4, 0x118),      // 38: fallthrough: sw $t3, 0x118($a0)
            jal_at(entry_pc + 39 * 4, entry_pc + 0x1000), // 39: join at jal __osDisableInt
            0,                     // 40: nop
            addu(4, 2, 0),         // 41: move $a0, $v0
            lui(8, 0x8005),        // 42: lui $t0, 0x8005
            lw(9, 8, 0x0100),      // 43: lw $t1, 0x0100($t0)
            sw(9, 16, 0x0c),       // 44: sw $t1, 0x0c($s0)
            jal_at(entry_pc + 45 * 4, entry_pc + 0x1020), // 45: jal __osRestoreInt
            sw(16, 8, 0x0100),     // 46: sw $s0, 0x0100($t0)
            lw(31, 29, 20),        // 47: lw $ra, 0x14($sp)
            lw(16, 29, 16),        // 48: lw $s0, 0x10($sp)
            JR_RA,                 // 49: jr $ra
            addiu(29, 29, 24),     // 50: addiu $sp, $sp, 24
        ];
        assert_eq!(words[INITIAL_ID_STORE_INDEX], sw(5, 4, 0x14));
        assert_eq!(words[FORWARD_BGEZ_INDEX], bgez(5, 5));
        words
    }

    /// Synthetic unoptimized (`-O0` stack-homing) `osCreateThread` whose
    /// body spans `total_words` (e.g. 112 words in `106..=120`).
    fn unoptimized_create_thread(entry_pc: u32, total_words: usize) -> Vec<u32> {
        let mut words = vec![
            addiu(29, 29, -48), // frame = 48 (a0..a3 @ 48..60, sp arg @ 64, pri @ 68)
            sw(31, 29, 28),
            sw(4, 29, 48),
            sw(5, 29, 52),
            sw(6, 29, 56),
            sw(7, 29, 60),
            // Clobber $a0..$a3 in registers so recognition must follow the
            // stack-homed copies across the unoptimized body.
            addiu(4, 0, 0),
            addiu(5, 0, 0),
            addiu(6, 0, 0),
            addiu(7, 0, 0),
            // t->id = id
            lw(14, 29, 48),
            0,
            lw(15, 29, 52),
            0,
            sw(15, 14, 0x14),
            // t->priority = pri (offset 68 = 48 + 20)
            lw(24, 29, 48),
            0,
            lw(25, 29, 68),
            0,
            sw(25, 24, 0x04),
            // t->next = 0, t->queue = 0, t->fp = 0
            lw(8, 29, 48),
            0,
            sw(0, 8, 0x00),
            lw(9, 29, 48),
            0,
            sw(0, 9, 0x08),
            lw(10, 29, 48),
            0,
            sw(0, 10, 0x18),
            // t->state = 1, t->flags = 0
            addiu(11, 0, 1),
            lw(12, 29, 48),
            0,
            sh(11, 12, 0x10),
            lw(13, 29, 48),
            0,
            sh(0, 13, 0x12),
            // t->context.pc = entry
            lw(14, 29, 48),
            0,
            lw(15, 29, 56),
            0,
            sw(15, 14, 0x11c),
            // t->context.a0 = (s64)(s32)arg
            lw(8, 29, 60),
            0,
            sra(9, 8, 31),
            lw(10, 29, 48),
            0,
            sw(9, 10, 0x38),
            sw(8, 10, 0x3c),
            // t->context.sp = (s64)((s32)sp - 16) (offset 64 = 48 + 16)
            lw(11, 29, 64),
            0,
            addiu(11, 11, -16),
            sw(11, 29, 24),
            lw(12, 29, 24),
            0,
            sra(13, 12, 31),
            lw(14, 29, 48),
            0,
            sw(13, 14, 0xf0),
            sw(12, 14, 0xf4),
            // t->context.ra = (s64)(s32)__osCleanupThread
            lui(15, 0x8004),
            addiu(15, 15, 0x3400),
            sra(24, 15, 31),
            lw(25, 29, 48),
            0,
            sw(24, 25, 0x100),
            sw(15, 25, 0x104),
            // t->context.sr, fpcsr, rcp
            ori(8, 0, 0xff03),
            lw(9, 29, 48),
            0,
            sw(8, 9, 0x118),
            lui(10, 0x0100),
            ori(10, 10, 0x0800),
            lw(11, 29, 48),
            0,
            sw(10, 11, 0x128),
            addiu(12, 0, 0x3f),
            lw(13, 29, 48),
            0,
            sw(12, 13, 0x12c),
        ];
        assert!(
            total_words >= words.len() + 17,
            "total_words={total_words} too small for epilogue"
        );
        while words.len() + 17 < total_words {
            words.push(0);
        }
        let disable_idx = words.len();
        words.extend([
            jal_at(entry_pc + disable_idx as u32 * 4, entry_pc + 0x1000),
            0,
            sw(2, 29, 20),
            lui(14, 0x8005),
            lw(15, 14, 0x0100),
            0,
            lw(24, 29, 48),
            0,
            sw(15, 24, 0x0c),
            sw(24, 14, 0x0100),
            lw(4, 29, 20),
        ]);
        let restore_idx = words.len();
        words.extend([
            jal_at(entry_pc + restore_idx as u32 * 4, entry_pc + 0x1020),
            0,
            lw(31, 29, 28),
            addiu(29, 29, 48),
            JR_RA,
            0,
        ]);
        assert_eq!(words.len(), total_words);
        words
    }

    #[test]
    fn forward_bgez_conditional_id_adjustment_is_uniquely_recognized() {
        let prefix = 6usize;
        let entry_vram = BASE + prefix as u32 * 4;
        let mut image = vec![0u32; prefix];
        image.extend(forward_branched_create_thread(entry_vram));
        image.extend([0u32; 16]);

        assert_eq!(
            discover_os_create_thread_host_binding(&image, BASE).unwrap(),
            HostBinding {
                symbol: HostBindingSymbol::OsCreateThread,
                vram: entry_vram,
            }
        );
    }

    #[test]
    fn unoptimized_112_word_create_thread_is_uniquely_recognized_within_128_word_window() {
        assert_eq!(
            host_binding_recognizer_window_words(HostBindingSymbol::OsCreateThread),
            128
        );

        let prefix = 8usize;
        let entry_vram = BASE + prefix as u32 * 4;
        let routine = unoptimized_create_thread(entry_vram, 112);
        assert!((106..=120).contains(&routine.len()));

        let mut image = vec![0u32; prefix];
        image.extend(&routine);
        image.extend([0u32; 20]);

        assert_eq!(
            discover_os_create_thread_host_binding(&image, BASE).unwrap(),
            HostBinding {
                symbol: HostBindingSymbol::OsCreateThread,
                vram: entry_vram,
            }
        );

        // External-reference fallback shape validation also uses the
        // 128-word window when ambiguity forces fallback.
        let second_vram = BASE + image.len() as u32 * 4;
        let mut ambiguous_image = image.clone();
        ambiguous_image.extend(unoptimized_create_thread(second_vram, 112));
        let external = ExternalSymbolTable::new("synthetic-unoptimized-112")
            .with(HostBindingSymbol::OsCreateThread, entry_vram);
        let resolved = discover_wm_block_runtime_host_bindings_with_external_reference(
            &ambiguous_image,
            BASE,
            &external,
        )
        .unwrap();
        assert!(resolved.contains(&ResolvedHostBinding {
            symbol: HostBindingSymbol::OsCreateThread,
            vram: entry_vram,
            provenance: ResolutionProvenance::ExternalReferenceValidated {
                source: "synthetic-unoptimized-112".into(),
            },
        }));

        // A routine whose `jr $ra` falls past word 128 stays out of window.
        let oversized = unoptimized_create_thread(entry_vram, 134);
        let mut oversized_image = vec![0u32; prefix];
        oversized_image.extend(oversized);
        assert!(matches!(
            discover_os_create_thread_host_binding(&oversized_image, BASE),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsCreateThread,
                candidates,
            }) if candidates.is_empty()
        ));
    }

    #[test]
    fn unconditional_id_overwrite_when_bgez_is_replaced_by_nop_is_rejected() {
        let prefix = 4usize;
        let entry_vram = BASE + prefix as u32 * 4;
        let mut routine = forward_branched_create_thread(entry_vram);
        routine[FORWARD_BGEZ_INDEX] = 0;

        let mut image = vec![0u32; prefix];
        image.extend(routine);
        image.extend([0u32; 8]);

        assert!(matches!(
            discover_os_create_thread_host_binding(&image, BASE),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsCreateThread,
                candidates,
            }) if candidates.is_empty()
        ));

        // Architecturally never-taken forward branches (`bne $zero, $zero`
        // and `bltz $zero`) also cannot bypass the overwrite.
        for never_taken in [bne(0, 0, 5), bltz(0, 5)] {
            let mut dead_branch = forward_branched_create_thread(entry_vram);
            dead_branch[FORWARD_BGEZ_INDEX] = never_taken;
            let mut dead_image = vec![0u32; prefix];
            dead_image.extend(dead_branch);
            assert!(matches!(
                discover_os_create_thread_host_binding(&dead_image, BASE),
                Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                    symbol: HostBindingSymbol::OsCreateThread,
                    candidates,
                }) if candidates.is_empty()
            ));
        }
    }

    #[test]
    fn missing_initial_id_store_even_with_forward_branch_is_rejected() {
        let prefix = 4usize;
        let entry_vram = BASE + prefix as u32 * 4;
        let mut routine = forward_branched_create_thread(entry_vram);
        routine[INITIAL_ID_STORE_INDEX] = 0;

        let mut image = vec![0u32; prefix];
        image.extend(routine);
        image.extend([0u32; 8]);

        assert!(matches!(
            discover_os_create_thread_host_binding(&image, BASE),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsCreateThread,
                candidates,
            }) if candidates.is_empty()
        ));
    }

    #[test]
    fn duplicate_forward_branched_create_thread_fails_closed_as_ambiguous() {
        let first_idx = 4usize;
        let second_idx = 72usize;
        let first_vram = BASE + first_idx as u32 * 4;
        let second_vram = BASE + second_idx as u32 * 4;
        let first = forward_branched_create_thread(first_vram);
        let second = forward_branched_create_thread(second_vram);

        let mut image = vec![0u32; second_idx + second.len() + 8];
        image[first_idx..first_idx + first.len()].copy_from_slice(&first);
        image[second_idx..second_idx + second.len()].copy_from_slice(&second);

        assert_eq!(
            discover_os_create_thread_host_binding(&image, BASE),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsCreateThread,
                candidates: vec![first_vram, second_vram],
            })
        );
    }

    #[test]
    fn branch_likely_delay_annulment_and_malformed_branch_shapes_are_enforced() {
        let entry_vram = BASE + 16;

        // 1. `bgezl $a1, +5` executes its delay slot (`sh $zero, 0x12($a0)`)
        // on the taken path and skips the `+0x14` overwrite.
        let mut likely_taken = forward_branched_create_thread(entry_vram);
        likely_taken[FORWARD_BGEZ_INDEX] = bgezl(5, 5);
        let mut img = vec![0u32; 4];
        img.extend(&likely_taken);
        assert_eq!(
            discover_os_create_thread_host_binding(&img, BASE).unwrap(),
            HostBinding {
                symbol: HostBindingSymbol::OsCreateThread,
                vram: entry_vram,
            }
        );

        // 2. `beql $a1, $zero, +5` whose delay slot overwrites `0x14($a0)`:
        // fallthrough annuls the delay slot and reaches a non-overwriting
        // path, whereas non-likely `beq` executes the delay slot on both
        // edges and is rejected.
        let mut base_clean = forward_branched_create_thread(entry_vram);
        base_clean[FORWARD_BGEZ_INDEX] = beql(5, 0, 5);
        base_clean[FORWARD_BGEZ_INDEX + 1] = sw(15, 4, 0x14);
        base_clean[35] = sh(0, 4, 0x12);
        base_clean[36] = 0;
        base_clean[37] = 0;
        base_clean[38] = 0;
        let mut annul_img = vec![0u32; 4];
        annul_img.extend(&base_clean);
        assert_eq!(
            discover_os_create_thread_host_binding(&annul_img, BASE).unwrap(),
            HostBinding {
                symbol: HostBindingSymbol::OsCreateThread,
                vram: entry_vram,
            }
        );

        base_clean[FORWARD_BGEZ_INDEX] = beq(5, 0, 5);
        let mut non_likely_img = vec![0u32; 4];
        non_likely_img.extend(&base_clean);
        assert!(matches!(
            discover_os_create_thread_host_binding(&non_likely_img, BASE),
            Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: HostBindingSymbol::OsCreateThread,
                candidates,
            }) if candidates.is_empty()
        ));

        // 3. `jal` or branch in a branch delay slot, or backward branch, is rejected.
        // First establish a passing control where `sh $zero, 0x12($a0)` is staged before the
        // branch and the delay slot is a plain `nop`, so mutating the slot isolates slot rejection.
        let mut slot_control = forward_branched_create_thread(entry_vram);
        slot_control[32] = sh(0, 4, 0x12);
        slot_control[31] = sw(3, 4, 0x12c);
        slot_control[FORWARD_BGEZ_INDEX + 1] = 0;
        assert!(
            super::super::thread::is_create_thread(&slot_control),
            "plain nop branch delay slot must match as positive control"
        );

        let mut jal_in_slot = slot_control.clone();
        jal_in_slot[FORWARD_BGEZ_INDEX + 1] = jal_at(entry_vram + 34 * 4, entry_vram + 0x1040);
        assert!(!super::super::thread::is_create_thread(&jal_in_slot));

        let mut branch_in_slot = slot_control.clone();
        branch_in_slot[FORWARD_BGEZ_INDEX + 1] = bgez(5, 2);
        assert!(!super::super::thread::is_create_thread(&branch_in_slot));

        let mut backward = slot_control;
        backward[FORWARD_BGEZ_INDEX] = bgez(5, -2);
        assert!(!super::super::thread::is_create_thread(&backward));
    }

    #[test]
    fn signed_constant_feasibility_overlapping_stores_return_slot_and_dynamic_backing() {
        let entry_vram = BASE + 16;

        // B1: Signed constant branch feasibility (word 9 sets `$v0 = +1`).
        // `bltz $v0, +5` is architecturally never taken -> fallthrough clobbers `+0x14` -> rejected.
        let mut bltz_pos = forward_branched_create_thread(entry_vram);
        bltz_pos[FORWARD_BGEZ_INDEX] = bltz(2, 5);
        assert!(
            !super::super::thread::is_create_thread(&bltz_pos),
            "impossible bltz on positive constant +1 must be pruned"
        );
        // `bgez $v0, +5` is architecturally always taken -> skips overwrite -> accepted.
        let mut bgez_pos = forward_branched_create_thread(entry_vram);
        bgez_pos[FORWARD_BGEZ_INDEX] = bgez(2, 5);
        assert!(
            super::super::thread::is_create_thread(&bgez_pos),
            "always-taken bgez on positive constant +1 must match"
        );
        // Negative constant `-1` in `$t8` (word 26): `bltz $t8, +5` always taken (matches),
        // `bgez $t8, +5` never taken (rejected).
        let mut bltz_neg = forward_branched_create_thread(entry_vram);
        bltz_neg[26] = addiu(24, 0, -1);
        bltz_neg[FORWARD_BGEZ_INDEX] = bltz(24, 5);
        assert!(super::super::thread::is_create_thread(&bltz_neg));
        let mut bgez_neg = bltz_neg.clone();
        bgez_neg[FORWARD_BGEZ_INDEX] = bgez(24, 5);
        assert!(!super::super::thread::is_create_thread(&bgez_neg));

        // B2: Dynamic recognition backing span must cover the matched CFG path through the final
        // `jr $ra` + delay slot (51 words), NOT stop at an early `jr $ra` inside a skipped arm (37).
        let mut early_jr = forward_branched_create_thread(entry_vram);
        early_jr[35] = JR_RA;
        early_jr[36] = 0;
        let expected_len = early_jr.len();
        assert_eq!(expected_len, 51);
        assert_eq!(
            super::super::thread::create_thread_matched_word_count(&early_jr),
            Some(expected_len)
        );
        let mut dyn_img = vec![0u32; 4];
        dyn_img.extend(&early_jr);
        let recognized = super::super::dynamic::recognize_dynamic_code_generation_host_bindings(
            &super::super::dynamic::DynamicCodeGenerationImage {
                va_start: BASE,
                words: &dyn_img,
                already_bound: &[],
            },
        )
        .unwrap();
        let binding = recognized
            .bindings
            .iter()
            .find(|b| b.symbol == HostBindingSymbol::OsCreateThread)
            .expect("dynamic recognition must bind forward-branched osCreateThread");
        assert_eq!(binding.vram, entry_vram);
        assert_eq!(
            binding.backing_words as usize,
            expected_len,
            "dynamic backing_words must span the full matched CFG path past the skipped early jr $ra"
        );

        // B3: Missing or malformed `jr $ra` delay slot is rejected; exact 128 vs 129 boundary.
        let mut missing_ret_slot = forward_branched_create_thread(entry_vram);
        missing_ret_slot.pop(); // ends directly at `JR_RA` with no delay slot
        assert!(!super::super::thread::is_create_thread(&missing_ret_slot));

        let mut malformed_ret_slot = forward_branched_create_thread(entry_vram);
        let last = malformed_ret_slot.len() - 1;
        malformed_ret_slot[last] = jal_at(entry_vram + (last as u32) * 4, entry_vram + 0x1040);
        assert!(!super::super::thread::is_create_thread(&malformed_ret_slot));

        let exact_128 = unoptimized_create_thread(entry_vram, 128);
        assert_eq!(exact_128.len(), 128);
        assert_eq!(
            super::super::thread::create_thread_matched_word_count(&exact_128),
            Some(128)
        );
        let over_129 = unoptimized_create_thread(entry_vram, 129);
        assert_eq!(over_129.len(), 129);
        assert!(!super::super::thread::is_create_thread(&over_129[..128]));

        // B4: Overlapping stores invalidate prior field evidence (`sh +0x14` clobbers `sw +0x14`;
        // `sw +0x10` clobbers `sh +0x10` and `sh +0x12`).
        let mut half_clobber_id = forward_branched_create_thread(entry_vram);
        half_clobber_id[FORWARD_BGEZ_INDEX] = 0; // nop
        half_clobber_id[36] = sh(0, 4, 0x14);
        assert!(
            !super::super::thread::is_create_thread(&half_clobber_id),
            "unconditional sh +0x14 must invalidate prior sw +0x14 Id evidence"
        );
        let mut word_clobber_state = forward_branched_create_thread(entry_vram);
        word_clobber_state[FORWARD_BGEZ_INDEX] = 0; // nop
        word_clobber_state[36] = sw(0, 4, 0x10);
        assert!(
            !super::super::thread::is_create_thread(&word_clobber_state),
            "unconditional sw +0x10 must invalidate prior sh +0x10/sh +0x12 evidence"
        );

        // NB2: Forward branch skipping an intervening negative-frame prologue is rejected.
        let mut skip_prologue = vec![
            addiu(29, 29, -24),
            bgez(5, 3), // jumps over index 3..=4 into body at index 5
            0,
            JR_RA,
            addiu(29, 29, -24), // intervening prologue
        ];
        skip_prologue.extend_from_slice(&forward_branched_create_thread(entry_vram)[1..]);
        assert!(
            !super::super::thread::is_create_thread(&skip_prologue),
            "forward branch skipping an intervening negative-frame prologue must be rejected"
        );

        // NB3: Branch depth exceeding MAX_BRANCH_DEPTH (5) fails closed.
        let deep = forward_branched_create_thread(entry_vram);
        // Splice 6 nested forward `bgez $a1, +2` hops (depth 6) right before word 39 (`jal`).
        let mut deep_words = deep[..39].to_vec();
        for _ in 0..6 {
            deep_words.push(bgez(5, 2)); // taken -> +2 (skips 1 nop), fallthrough -> +1
            deep_words.push(0); // delay slot
            deep_words.push(0); // skipped word
        }
        let shift = 6 * 3;
        for &w in &deep[39..] {
            deep_words.push(w);
        }
        // Fix jal targets (relative PCs stayed in same 256 MiB region) and bgez offset at 33.
        deep_words[39 + shift] = jal_at(entry_vram + ((39 + shift) as u32) * 4, entry_vram + 0x1000);
        deep_words[45 + shift] = jal_at(entry_vram + ((45 + shift) as u32) * 4, entry_vram + 0x1020);
        assert!(
            !super::super::thread::is_create_thread(&deep_words),
            "branch depth > MAX_BRANCH_DEPTH (5) must fail closed"
        );

        // Round-2 B4: Overwriting an incoming stack argument (`0x2c($sp)` = priority,
        // `0x28($sp)` = stack arg) before loading it invalidates its seeded provenance.
        let mut clobbered_pri_arg = forward_branched_create_thread(entry_vram);
        clobbered_pri_arg[2] = sw(0, 29, 0x2c);
        assert!(
            !super::super::thread::is_create_thread(&clobbered_pri_arg),
            "overwriting priority stack slot before load must invalidate Priority provenance"
        );
        let mut clobbered_sp_arg = forward_branched_create_thread(entry_vram);
        clobbered_sp_arg[2] = sw(0, 29, 0x28);
        assert!(
            !super::super::thread::is_create_thread(&clobbered_sp_arg),
            "overwriting stack-arg slot before load must invalidate StackArgument provenance"
        );

        // Round-2 B3: `eret` (0x4200_0018) is rejected in both the body and `jr $ra` delay slot.
        let mut eret_ret_slot = forward_branched_create_thread(entry_vram);
        eret_ret_slot[50] = 0x4200_0018;
        assert!(
            !super::super::thread::is_create_thread(&eret_ret_slot),
            "eret in jr $ra delay slot must be rejected"
        );
        let mut eret_body = forward_branched_create_thread(entry_vram);
        eret_body[40] = 0x4200_0018;
        assert!(
            !super::super::thread::is_create_thread(&eret_body),
            "eret in plain body / jal delay slot must be rejected"
        );

        // Round-2/3 B2: Min-index topological sweep guarantees earlier fallthrough returns
        // at word 51 never inspect words beyond index 50, even when a taken branch target
        // at word 53 itself carries a valid `[jr $ra, nop]` return at word 55.
        let mut trailing_branch = forward_branched_create_thread(entry_vram);
        trailing_branch[41] = bgez(5, 11); // taken -> word 53; fallthrough -> returns at 51
        trailing_branch.extend([0u32, 0, JR_RA, 0]); // words 51, 52, 53 (jr $ra), 54 (nop)
        assert_eq!(
            super::super::thread::create_thread_matched_word_count(&trailing_branch),
            Some(51),
            "fallthrough return at 51 must be evaluated before the taken edge at 53"
        );
        assert_eq!(
            super::super::thread::create_thread_matched_word_count(&trailing_branch[..51]),
            Some(51),
            "truncating to matched_word_count must yield the identical match"
        );
        let mut trailing_with_prologue = trailing_branch.clone();
        trailing_with_prologue[51] = addiu(29, 29, -24);
        assert_eq!(
            super::super::thread::create_thread_matched_word_count(&trailing_with_prologue),
            Some(51),
            "mutating word 51 outside the recorded backing span must not alter fallthrough recognition"
        );
        // Conversely, when fallthrough fails before returning (eret at word 49), the taken
        // path to word 53 returns Some(55) (covering word 51 in its backing span) and is
        // rejected if word 51 holds an intervening negative-frame prologue.
        let mut taken_only = trailing_branch.clone();
        taken_only[49] = 0x4200_0018;
        assert_eq!(
            super::super::thread::create_thread_matched_word_count(&taken_only),
            Some(55),
            "when only the taken path matches, backing span must extend through word 55"
        );
        taken_only[51] = addiu(29, 29, -24);
        assert_eq!(
            super::super::thread::create_thread_matched_word_count(&taken_only),
            None,
            "taken path must still reject an intervening negative-frame prologue at word 51"
        );

        // Round-3 min-words-return-span: a complete return before MIN_WORDS (42) must be
        // rejected even inside a >=42-word slice so `Some(n)` universally implies `[..n] == Some(n)`.
        let mut short_return = forward_branched_create_thread(entry_vram);
        short_return[33] = sh(0, 4, 0x12);
        short_return[34] = jal_at(entry_vram + 34 * 4, entry_vram + 0x1000);
        short_return[35] = 0;
        short_return[36] = JR_RA;
        short_return[37] = 0;
        assert_eq!(
            super::super::thread::create_thread_matched_word_count(&short_return),
            None,
            "returns shorter than MIN_WORDS (42) must not match inside a larger slice"
        );
        assert_eq!(
            super::super::thread::create_thread_matched_word_count(&short_return[..38]),
            None
        );
    }
}

mod os_stop_timer {
    use super::*;

    const BASE: u32 = 0x8000_2000;
    const SYMBOL: HostBindingSymbol = HostBindingSymbol::OsStopTimer;
    const FRAME: i16 = 40;
    const JR_RA: u32 = 0x03e0_0008;

    fn i(opcode: u32, rt: u32, rs: u32, imm: i16) -> u32 {
        opcode << 26 | rs << 21 | rt << 16 | u32::from(imm as u16)
    }

    fn r(funct: u32, rd: u32, rs: u32, rt: u32) -> u32 {
        rs << 21 | rt << 16 | rd << 11 | funct
    }

    fn mov(dst: u32, src: u32) -> u32 {
        r(0x25, dst, src, 0)
    }

    fn jal(slot: u32) -> u32 {
        0x0c00_1000 | slot
    }

    fn branch(words: &mut [u32], at: usize, target: usize) {
        words[at] |= (target - at - 1) as u32;
    }

    #[derive(Clone, Copy)]
    struct Shape {
        /// `t` spilled to the caller's argument slot and reloaded
        /// (unoptimized), rather than held in `$s1`.
        spilled: bool,
        /// The interrupt mask is restored before the unlink instead of after.
        restore_before_unlink: bool,
        /// The frame is torn down before `jr $ra` instead of in its delay slot.
        frame_restored_before_return: bool,
        /// One word placed just before the value carry.
        before_carry: Option<u32>,
    }

    const PLAIN: Shape = Shape {
        spilled: false,
        restore_before_unlink: false,
        frame_restored_before_return: false,
        before_carry: None,
    };

    fn stop_timer(shape: Shape) -> Vec<u32> {
        let timer = if shape.spilled { 8 } else { 17 };
        let mut words = vec![
            i(9, 29, 29, -FRAME),
            i(0x2b, 31, 29, 28),
            i(0x2b, 16, 29, 24),
            if shape.spilled {
                i(0x2b, 4, 29, FRAME)
            } else {
                mov(timer, 4)
            },
        ];
        if shape.spilled {
            words.push(i(0x23, timer, 29, FRAME));
        }
        words.push(i(0x23, 15, timer, 0));
        let null_check = words.len();
        words.extend([i(5, 0, 15, 0), 0]);
        let early_return = words.len();
        words.extend([i(4, 0, 0, 0), i(9, 2, 0, -1)]);
        let unlink = words.len();
        words.extend([jal(0), 0, mov(16, 2)]);
        let restore = [jal(1), mov(4, 16)];
        if shape.restore_before_unlink {
            words.extend(restore);
        }
        if shape.spilled {
            words.push(i(0x23, timer, 29, FRAME));
        }
        words.extend([i(0x23, 25, timer, 0), i(0x23, 24, timer, 4)]);
        words.extend(shape.before_carry);
        words.extend([
            // t->next->value += t->value, as two 32-bit halves with a carry.
            i(9, 9, 25, 16),
            i(0x23, 11, 9, 4),
            i(0x23, 13, timer, 20),
            i(0x23, 10, 9, 0),
            i(0x23, 12, timer, 16),
            r(0x21, 15, 11, 13),
            r(0x2b, 1, 15, 13),
            r(0x21, 14, 1, 10),
            r(0x21, 14, 14, 12),
            i(0x2b, 14, 9, 0),
            i(0x2b, 15, 9, 4),
            // Unlink and clear.
            i(0x2b, 25, 24, 0),
            i(0x2b, 24, 25, 4),
            i(0x2b, 0, timer, 0),
            i(0x2b, 0, timer, 4),
        ]);
        if !shape.restore_before_unlink {
            words.extend(restore);
        }
        words.push(i(9, 2, 0, 0));
        let epilogue = words.len();
        words.extend([i(0x23, 31, 29, 28), i(0x23, 16, 29, 24)]);
        if shape.frame_restored_before_return {
            words.extend([i(9, 29, 29, FRAME), JR_RA, 0]);
        } else {
            words.extend([JR_RA, i(9, 29, 29, FRAME)]);
        }
        branch(&mut words, null_check, unlink);
        branch(&mut words, early_return, epilogue);
        words
    }

    /// The 75-word `osSetTimer` fixture the probe tests bind.
    fn set_timer() -> Vec<u32> {
        let mut words = vec![0u32; 75];
        for (at, word) in [
            (0, 0x27bd_ffe0),
            (1, 0x8fa2_0030),
            (2, 0x8fa3_0034),
            (4, 0x0080_8021),
            (8, 0xae00_0000),
            (9, 0xae00_0004),
            (10, 0xae06_0010),
            (11, 0xae07_0014),
            (12, 0xae02_0008),
            (13, 0xae03_000c),
            (14, 0x8fa4_0038),
            (15, 0x8fa5_003c),
            (17, 0xae04_0018),
            (19, 0xae04_0018),
            (20, 0xae02_0010),
            (21, 0xae03_0014),
            (22, 0xae04_0018),
            (23, jal(0)),
            (24, 0xae05_001c),
            (30, jal(1)),
            (58, jal(2)),
            (59, 0x0200_2021),
            (64, jal(3)),
            (66, jal(4)),
            (68, 0x0000_1021),
            (73, JR_RA),
            (74, 0x27bd_0020),
        ] {
            words[at] = word;
        }
        words
    }

    #[test]
    fn os_stop_timer_matches_register_resident_and_spilled_paths() {
        assert!(!WM_BLOCK_RUNTIME_HOST_SYMBOLS.contains(&SYMBOL));
        assert_eq!(discover_stop_timer_host_binding(&[], BASE), Ok(None));
        for spilled in [false, true] {
            for frame_restored_before_return in [false, true] {
                let shape = Shape {
                    spilled,
                    frame_restored_before_return,
                    ..PLAIN
                };
                let words = stop_timer(shape);
                assert_eq!(
                    discover_stop_timer_host_binding(&words, BASE),
                    Ok(Some(HostBinding {
                        symbol: SYMBOL,
                        vram: BASE
                    })),
                    "spilled={spilled} frame_restored_before_return={frame_restored_before_return}"
                );
                let double = [words.as_slice(), words.as_slice()].concat();
                assert_eq!(
                    discover_stop_timer_host_binding(&double, BASE),
                    Err(HostBindingDiscoveryError::NonUniqueSemanticMatch {
                        symbol: SYMBOL,
                        candidates: vec![BASE, BASE + words.len() as u32 * 4],
                    })
                );
            }
        }
    }

    #[test]
    fn os_stop_timer_requires_every_contract_clause() {
        let words = stop_timer(PLAIN);
        for (clause, expected, replacement) in [
            ("t->next is tested against NULL", i(5, 0, 15, 3), 0),
            (
                "the not-linked side of the NULL test returns -1",
                i(5, 0, 15, 3),
                i(4, 0, 15, 3),
            ),
            (
                "an inactive timer reports -1",
                i(9, 2, 0, -1),
                i(9, 2, 0, 0),
            ),
            (
                "the remaining value is carried into t->next",
                i(9, 9, 25, 16),
                i(9, 9, 24, 16),
            ),
            ("the carried high word is stored", i(0x2b, 14, 9, 0), 0),
            ("the carried low word is stored", i(0x2b, 15, 9, 4), 0),
            (
                "the low-word carry reaches the high word",
                r(0x2b, 1, 15, 13),
                0,
            ),
            ("t->prev->next = t->next", i(0x2b, 25, 24, 0), 0),
            (
                "t->next->prev = t->prev",
                i(0x2b, 24, 25, 4),
                i(0x2b, 24, 25, 8),
            ),
            ("t->next is cleared", i(0x2b, 0, 17, 0), 0),
            ("t->prev is cleared", i(0x2b, 0, 17, 4), 0),
            (
                "the saved interrupt mask is restored",
                mov(4, 16),
                mov(4, 0),
            ),
            ("an active stop returns 0", i(9, 2, 0, 0), i(9, 2, 0, 1)),
            (
                "the frame is restored",
                i(9, 29, 29, FRAME),
                i(9, 29, 29, 32),
            ),
        ] {
            let mut wrong = words.clone();
            let at = wrong
                .iter()
                .position(|&word| word == expected)
                .unwrap_or_else(|| panic!("fixture lacks the word for: {clause}"));
            wrong[at] = replacement;
            assert_eq!(
                discover_stop_timer_host_binding(&wrong, BASE),
                Ok(None),
                "accepted a routine without: {clause}"
            );
        }
    }

    /// Each control-flow rewrite keeps every instruction the linear text
    /// needs, so only path-following rejects it.
    #[test]
    fn os_stop_timer_facts_must_hold_on_the_paths_that_execute() {
        let words = stop_timer(PLAIN);
        let at = |word: u32| words.iter().position(|&w| w == word).unwrap();
        let null_check = at(i(5, 0, 15, 3));
        let early_return = at(i(9, 2, 0, -1)) - 1;
        let unlink = null_check + 4;
        let success = at(i(9, 2, 0, 0));
        let offset = |from: usize, to: usize| (to - from - 1) as i16;

        let mut inactive_enters_unlink = words.clone();
        inactive_enters_unlink[early_return] = i(4, 0, 0, offset(early_return, unlink));

        let mut linked_skips_the_work = words.clone();
        linked_skips_the_work[null_check] = i(5, 0, 15, offset(null_check, success));

        let mut return_slot_overwrites_v0 = stop_timer(Shape {
            frame_restored_before_return: true,
            ..PLAIN
        });
        *return_slot_overwrites_v0.last_mut().unwrap() = i(9, 2, 0, 1);

        let mut no_return_delay_slot = stop_timer(Shape {
            frame_restored_before_return: true,
            ..PLAIN
        });
        no_return_delay_slot.pop();

        // `beq` polarity whose not-linked block sits past the first return,
        // outside the span a dynamic binding would back.
        let mut inactive_after_return = words.clone();
        let tail = inactive_after_return.len();
        inactive_after_return[null_check] = i(4, 0, 15, offset(null_check, tail));
        inactive_after_return[early_return] = 0;
        inactive_after_return[early_return + 1] = 0;
        inactive_after_return.extend([i(9, 2, 0, -1), JR_RA, i(9, 29, 29, FRAME)]);

        for (case, wrong) in [
            (
                "the not-linked side jumps into the unlink",
                inactive_enters_unlink,
            ),
            (
                "the linked side skips the masked unlink",
                linked_skips_the_work,
            ),
            (
                "the return delay slot overwrites v0",
                return_slot_overwrites_v0,
            ),
            ("the return has no delay slot", no_return_delay_slot),
            (
                "the not-linked block lies past the first return",
                inactive_after_return,
            ),
        ] {
            assert!(
                !super::super::timer::is_stop_timer(&wrong),
                "accepted: {case}"
            );
        }
    }

    #[test]
    fn os_stop_timer_requires_value_provenance_widths_and_feasible_paths() {
        use super::super::timer::is_stop_timer;
        let words = stop_timer(PLAIN);
        let at = |word: u32| words.iter().position(|&w| w == word).unwrap();
        let replaced = |pairs: &[(u32, u32)]| {
            let mut wrong = words.clone();
            for &(from, to) in pairs {
                let index = at(from);
                wrong[index] = to;
            }
            wrong
        };
        let high_store = i(0x2b, 14, 9, 0);
        let low_store = i(0x2b, 15, 9, 4);
        let carry = r(0x2b, 1, 15, 13);
        let null_load = i(0x23, 15, 17, 0);
        let null_check = at(i(5, 0, 15, 3));
        let skip_value = |before_carry| {
            stop_timer(Shape {
                before_carry: Some(before_carry),
                ..PLAIN
            })
        };
        let mut torn_down_late = stop_timer(Shape {
            frame_restored_before_return: true,
            ..PLAIN
        });
        let early_return = torn_down_late
            .iter()
            .position(|&w| w == i(9, 2, 0, -1))
            .unwrap()
            - 1;
        let jr = torn_down_late.iter().position(|&w| w == JR_RA).unwrap();
        torn_down_late[early_return] = i(4, 0, 0, (jr - early_return - 1) as i16);
        let mut stores_outside_frame = words.clone();
        stores_outside_frame[null_check + 1] = i(0x2b, 0, 29, 0x400);

        assert!(
            is_stop_timer(&skip_value(0)),
            "a nop before the carry is harmless"
        );
        for (case, wrong) in [
            (
                "the carry compares the low sum with itself",
                replaced(&[(carry, r(0x2b, 1, 15, 15))]),
            ),
            (
                "the high word stores the carry alone",
                replaced(&[(high_store, i(0x2b, 1, 9, 0))]),
            ),
            (
                "the low sum is stored as a doubleword",
                replaced(&[(high_store, i(0x3f, 15, 9, 0)), (low_store, 0)]),
            ),
            (
                "t->next is loaded as a doubleword",
                replaced(&[(null_load, i(0x37, 15, 17, 0))]),
            ),
            (
                "a coprocessor branch leaves the span",
                skip_value(0x4501_0040),
            ),
            (
                "an always-taken branch skips the value carry",
                skip_value(i(4, 17, 17, 11)),
            ),
            (
                "the not-linked side skips the frame teardown",
                torn_down_late,
            ),
            ("a path stores outside its frame", stores_outside_frame),
        ] {
            assert!(!is_stop_timer(&wrong), "accepted: {case}");
        }
    }

    /// Round-4 review mutations: doubleword widths, spill widths, exception
    /// transfers, constant branches and stack displacement.
    #[test]
    fn os_stop_timer_tracks_widths_constant_branches_and_the_stack() {
        use super::super::timer::is_stop_timer;
        let words = stop_timer(PLAIN);
        let carry_start = words.iter().position(|&w| w == i(9, 9, 25, 16)).unwrap();
        let with_carry = |block: &[u32]| {
            let mut changed = words.clone();
            let mut block = block.to_vec();
            block.resize(11, 0);
            changed[carry_start..carry_start + 11].copy_from_slice(&block);
            changed
        };
        let ld = |rt, base| i(0x37, rt, base, 16);
        let sd_sum = i(0x3f, 15, 25, 16);
        let skip_value = |before_carry| {
            stop_timer(Shape {
                before_carry: Some(before_carry),
                ..PLAIN
            })
        };
        let spilled = stop_timer(Shape {
            spilled: true,
            ..PLAIN
        });
        let spill = spilled
            .iter()
            .position(|&w| w == i(0x2b, 4, 29, FRAME))
            .unwrap();
        let spilled_with = |at: usize, word: Option<u32>, replace: bool| {
            let mut changed = spilled.clone();
            match (word, replace) {
                (Some(word), true) => changed[at] = word,
                (Some(word), false) => changed.insert(at, word),
                (None, _) => {}
            }
            changed
        };
        let torn_down_with_slot = |slot: u32| {
            let mut changed = stop_timer(Shape {
                frame_restored_before_return: true,
                ..PLAIN
            });
            *changed.last_mut().unwrap() = slot;
            changed
        };

        for (case, right) in [
            (
                "ld, ld, daddu, sd",
                with_carry(&[ld(11, 25), ld(13, 17), r(0x2d, 15, 11, 13), sd_sum]),
            ),
            (
                "a doubleword sum spilled and reloaded as a doubleword",
                with_carry(&[
                    ld(11, 25),
                    ld(13, 17),
                    r(0x2d, 15, 11, 13),
                    i(0x3f, 15, 29, 16),
                    i(0x37, 15, 29, 16),
                    sd_sum,
                ]),
            ),
            (
                "a word store beside the spill slot",
                spilled_with(spill + 1, Some(i(0x2b, 0, 29, FRAME + 4)), false),
            ),
            ("bltz $zero never branches", skip_value(i(1, 0, 0, 11))),
            (
                "the caller's argument area after teardown",
                torn_down_with_slot(i(0x2b, 0, 29, 0)),
            ),
        ] {
            assert!(is_stop_timer(&right), "rejected: {case}");
        }
        for (case, wrong) in [
            (
                "addu truncates the doubleword sum",
                with_carry(&[ld(11, 25), ld(13, 17), r(0x21, 15, 11, 13), sd_sum]),
            ),
            (
                "an addu move truncates a doubleword addend",
                with_carry(&[
                    ld(11, 25),
                    ld(13, 17),
                    r(0x21, 14, 11, 0),
                    r(0x2d, 15, 14, 13),
                    sd_sum,
                ]),
            ),
            (
                "a word spill truncates the doubleword sum",
                with_carry(&[
                    ld(11, 25),
                    ld(13, 17),
                    r(0x2d, 15, 11, 13),
                    i(0x2b, 15, 29, 16),
                    i(0x23, 15, 29, 16),
                    sd_sum,
                ]),
            ),
            (
                "daddu sums words",
                with_carry(&[
                    i(0x23, 11, 25, 20),
                    i(0x23, 13, 17, 20),
                    r(0x2d, 15, 11, 13),
                    sd_sum,
                ]),
            ),
            (
                "t is spilled as a doubleword and reloaded as a word",
                spilled_with(spill, Some(i(0x3f, 4, 29, FRAME)), true),
            ),
            (
                "a halfword store overwrites the spill slot",
                spilled_with(spill + 1, Some(i(0x29, 0, 29, FRAME + 2)), false),
            ),
            ("eret", skip_value(0x4200_0018)),
            ("syscall", skip_value(0x0000_000c)),
            ("break", skip_value(0x0000_000d)),
            ("teq", skip_value(r(0x34, 0, 0, 0))),
            ("teqi", skip_value(i(1, 0x0c, 0, 0))),
            ("bgez $zero skips the carry", skip_value(i(1, 1, 0, 11))),
            ("bgezl $zero skips the carry", skip_value(i(1, 3, 0, 11))),
            ("blez $zero skips the carry", skip_value(i(6, 0, 0, 11))),
            (
                "the frame is torn down twice",
                torn_down_with_slot(i(9, 29, 29, FRAME)),
            ),
            (
                "a store past the argument area after teardown",
                torn_down_with_slot(i(0x2b, 0, 29, 16)),
            ),
            ("$sp written by a move", skip_value(mov(29, 16))),
        ] {
            assert!(!is_stop_timer(&wrong), "accepted: {case}");
        }
    }

    #[test]
    fn os_stop_timer_path_cap_counts_every_path() {
        use super::super::timer::is_stop_timer_within;
        let words = stop_timer(PLAIN);
        assert!(is_stop_timer_within(&words, 2));
        assert!(!is_stop_timer_within(&words, 1));
    }

    #[test]
    fn an_unlink_outside_the_interrupt_mask_is_not_os_stop_timer() {
        let unmasked = stop_timer(Shape {
            restore_before_unlink: true,
            ..PLAIN
        });
        assert_eq!(discover_stop_timer_host_binding(&unmasked, BASE), Ok(None));
    }

    #[test]
    fn os_set_timer_and_os_stop_timer_are_not_confused_in_either_direction() {
        let stop = stop_timer(PLAIN);
        let set = set_timer();
        assert!(super::super::timer::is_stop_timer(&stop));
        assert!(super::super::timer::is_set_timer(&set));
        assert!(!super::super::timer::is_set_timer(&stop));
        assert!(!super::super::timer::is_stop_timer(&set));
    }

    #[test]
    fn an_ambiguous_os_stop_timer_beside_a_host_os_set_timer_falls_back_to_guest_kernel() {
        let words = stop_timer(PLAIN);
        assert_eq!(
            stop_timer_beside_host_set_timer(&words, BASE),
            StopTimerBesideHostSetTimer::Bind(HostBinding {
                symbol: SYMBOL,
                vram: BASE
            })
        );
        assert_eq!(
            stop_timer_beside_host_set_timer(&set_timer(), BASE),
            StopTimerBesideHostSetTimer::Absent
        );
        let double = [words.as_slice(), words.as_slice()].concat();
        assert_eq!(
            stop_timer_beside_host_set_timer(&double, BASE),
            StopTimerBesideHostSetTimer::GuestKernel(
                HostBindingDiscoveryError::NonUniqueSemanticMatch {
                    symbol: SYMBOL,
                    candidates: vec![BASE, BASE + words.len() as u32 * 4],
                }
            )
        );
    }

    const HOST_SET_TIMER: HostBinding = HostBinding {
        symbol: HostBindingSymbol::OsSetTimer,
        vram: 0x8000_0400,
    };

    /// The stop is admitted only beside a host setter, and depends on every
    /// one, so the eviction cascade drops it with a setter it relied on.
    #[test]
    fn dynamic_os_stop_timer_is_bound_only_beside_a_host_os_set_timer() {
        let stop_dependencies = |image: &[u32], already_bound: &[HostBinding]| {
            super::super::dynamic::recognize_dynamic_code_generation_host_bindings(
                &super::super::dynamic::DynamicCodeGenerationImage {
                    va_start: BASE,
                    words: image,
                    already_bound,
                },
            )
            .unwrap()
            .bindings
            .into_iter()
            .find(|b| b.symbol == SYMBOL)
            .map(|b| b.depends_on_bindings)
        };
        let mut image = vec![0u32; 4];
        image.extend(stop_timer(PLAIN));
        assert_eq!(
            stop_dependencies(&image, &[]),
            None,
            "a guest osSetTimer keeps its own osStopTimer"
        );
        assert_eq!(
            stop_dependencies(&image, &[HOST_SET_TIMER]),
            Some(vec![HOST_SET_TIMER.vram])
        );

        let setter_vram = BASE + image.len() as u32 * 4;
        image.extend(set_timer());
        assert_eq!(stop_dependencies(&image, &[]), Some(vec![setter_vram]));
    }

    /// A dynamic binding's invalidation span is the recognized body: it ends
    /// at the first `jr $ra` and its delay slot, whichever schedule tears the
    /// frame down, and never reaches the live words that follow.
    #[test]
    fn dynamic_os_stop_timer_backing_ends_after_the_return_delay_slot() {
        for frame_restored_before_return in [false, true] {
            let words = stop_timer(Shape {
                frame_restored_before_return,
                ..PLAIN
            });
            let mut image = vec![0u32; 4];
            image.extend(&words);
            image.extend([i(9, 8, 0, 1); 64]);
            let recognized =
                super::super::dynamic::recognize_dynamic_code_generation_host_bindings(
                    &super::super::dynamic::DynamicCodeGenerationImage {
                        va_start: BASE,
                        words: &image,
                        already_bound: &[HOST_SET_TIMER],
                    },
                )
                .unwrap();
            let binding = recognized
                .bindings
                .iter()
                .find(|b| b.symbol == SYMBOL)
                .expect("dynamic recognition binds osStopTimer");
            assert_eq!(binding.vram, BASE + 16);
            assert_eq!(
                binding.backing_words as usize,
                words.len(),
                "frame_restored_before_return={frame_restored_before_return}"
            );
        }
    }
}

mod os_jam_mesg {
    use super::*;

    fn i(opcode: u32, rt: u32, rs: u32, imm: i16) -> u32 {
        opcode << 26 | rs << 21 | rt << 16 | u32::from(imm as u16)
    }

    fn r(funct: u32, rd: u32, rs: u32, rt: u32) -> u32 {
        rs << 21 | rt << 16 | rd << 11 | funct
    }

    fn mov(dst: u32, src: u32) -> u32 {
        r(0x25, dst, src, 0)
    }

    const JAL: u32 = 0x0c00_1000;
    const JR_RA: u32 = 0x03e0_0008;
    const FIRST_STORE: u32 = 0xae09_000c; // sw t1, 12(s0)
    const MESSAGE_STORE: u32 = 0xad91_0000; // sw s1, 0(t4)

    /// `osJamMesg(mq, msg, flag)` with the queue and message in saved
    /// registers, or spilled to the caller's argument slots and reloaded.
    pub(super) fn jam_mesg(spilled: bool) -> Vec<u32> {
        let (queue, message) = if spilled { (8, 9) } else { (16, 17) };
        let mut words = vec![i(9, 29, 29, -40), i(0x2b, 31, 29, 36)];
        if spilled {
            words.extend([i(0x2b, 4, 29, 40), i(0x2b, 5, 29, 44)]);
        } else {
            words.extend([
                i(0x2b, 16, 29, 16),
                i(0x2b, 17, 29, 20),
                mov(16, 4),
                mov(17, 5),
            ]);
        }
        words.extend([JAL, 0]);
        if spilled {
            words.extend([i(0x23, queue, 29, 40), i(0x23, message, 29, 44)]);
        }
        let (first_store, message_store) = if spilled {
            (i(0x2b, 11, queue, 12), i(0x2b, message, 14, 0))
        } else {
            (FIRST_STORE, MESSAGE_STORE)
        };
        let (first_jammed, slot) = if spilled { (11, 14) } else { (9, 12) };
        words.extend([
            i(0x23, 2, queue, 8),
            i(0x23, 15, queue, 16),
            i(0x23, 24, queue, 12),
            r(0x21, 25, 24, 15),
            i(9, 10, 25, -1),
            r(0x1b, 0, 10, 15),
            i(5, 0, 15, 2),
            0,
            0x0007_000d,
            r(0x10, first_jammed, 0, 0),
            first_store,
            i(0x23, 13, queue, 20),
            r(0x00, 3, 0, first_jammed) | 2 << 6,
            r(0x21, slot, 13, 3),
            message_store,
            i(9, 6, 2, 1),
            i(0x2b, 6, queue, 8),
            JAL,
            0,
            i(0x23, 31, 29, 36),
        ]);
        if !spilled {
            words.extend([i(0x23, 16, 29, 16), i(0x23, 17, 29, 20)]);
        }
        words.extend([JR_RA, i(9, 29, 29, 40)]);
        words
    }

    #[test]
    fn os_jam_mesg_is_recognized_register_resident_and_spilled() {
        use super::super::mesg::is_jam_mesg;
        for spilled in [false, true] {
            assert!(is_jam_mesg(&jam_mesg(spilled)), "spilled={spilled}");
            let mut image = vec![0u32; 8];
            image.extend(jam_mesg(spilled));
            image.extend([0u32; 8]);
            assert!(guest_jam_mesg_present(&image), "spilled={spilled}");
        }
    }

    #[test]
    fn os_jam_mesg_is_recognized_in_other_compiler_shapes() {
        use super::super::mesg::is_jam_mesg;
        let replaced = |from: &[u32], to: &[u32]| {
            let mut words = jam_mesg(false);
            let at = words
                .windows(from.len())
                .position(|window| window == from)
                .unwrap();
            words[at..at + from.len()].copy_from_slice(to);
            words
        };
        assert!(
            is_jam_mesg(&replaced(
                &[r(0x21, 25, 24, 15), i(9, 10, 25, -1)],
                &[i(9, 25, 24, -1), r(0x21, 10, 25, 15)],
            )),
            "(first - 1) + msgCount"
        );
        assert!(
            is_jam_mesg(&replaced(
                &[i(0x2b, 6, 16, 8), JAL],
                &[JAL, i(0x2b, 6, 16, 8)]
            )),
            "the validCount store in the restore call's delay slot"
        );
    }

    #[test]
    fn os_jam_mesg_requires_the_front_insert() {
        use super::super::mesg::is_jam_mesg;
        let words = jam_mesg(false);
        let at = |word: u32| words.iter().position(|&w| w == word).unwrap();
        let replaced = |from: u32, to: u32| {
            let mut wrong = words.clone();
            wrong[at(from)] = to;
            wrong
        };
        for (case, wrong) in [
            (
                "first is not written back (a send)",
                replaced(FIRST_STORE, 0),
            ),
            (
                "first steps forward (a receive)",
                replaced(i(9, 10, 25, -1), i(9, 10, 24, 1)),
            ),
            (
                "the slot is read, not written",
                replaced(MESSAGE_STORE, i(0x23, 17, 12, 0)),
            ),
            (
                "validCount shrinks",
                replaced(i(9, 6, 2, 1), i(9, 6, 2, -1)),
            ),
            (
                "the message is not the argument",
                replaced(MESSAGE_STORE, i(0x2b, 0, 12, 0)),
            ),
        ] {
            assert!(!is_jam_mesg(&wrong), "accepted: {case}");
        }
    }

    #[test]
    fn send_and_receive_are_not_os_jam_mesg() {
        let (words, _, _) = super::external_reference_fallback::wm_block_15_image();
        assert!(!guest_jam_mesg_present(&words));
    }
}

mod os_destroy_thread {
    use super::*;

    #[derive(Clone, Copy, PartialEq)]
    enum Item {
        W(u32),
        Branch(u32, u32, u32, &'static str),
        Label(&'static str),
    }
    use Item::{Branch, Label, W};

    fn i(opcode: u32, rt: u32, rs: u32, imm: i16) -> u32 {
        opcode << 26 | rs << 21 | rt << 16 | u32::from(imm as u16)
    }

    fn mov(dst: u32, src: u32) -> u32 {
        src << 21 | dst << 11 | 0x25
    }

    fn assemble(items: &[Item]) -> Vec<u32> {
        let mut labels = BTreeMap::new();
        let mut index = 0;
        for item in items {
            match item {
                Label(name) => {
                    labels.insert(*name, index);
                }
                _ => index += 1,
            }
        }
        let mut words = Vec::new();
        for item in items {
            match *item {
                W(word) => words.push(word),
                Branch(opcode, rs, rt, label) => {
                    let offset = labels[label] - (words.len() as i32 + 1);
                    words.push(i(opcode, rt, rs, offset as i16));
                }
                Label(_) => {}
            }
        }
        words
    }

    const JAL: u32 = 0x0c00_1000;
    const JR_RA: u32 = 0x03e0_0008;
    const SENTINEL: u32 = 0x2401_ffff; // addiu at, zero, -1
    const INNER_UNLINK: u32 = 0xad0b_000c; // sw t3, 12(t0)
    const HEAD_UNLINK: u32 = 0xac39_1238; // sw t9, 0x1238(at)
    const THREAD_LINK: u32 = 0x8e0b_000c; // lw t3, 12(s0)

    /// `osDestroyThread(t)` with `t` in a saved register.
    fn destroy_thread() -> Vec<u32> {
        assemble(&destroy_thread_items())
    }

    fn destroy_thread_items() -> Vec<Item> {
        vec![
            W(i(9, 29, 29, -32)),
            W(i(0x2b, 31, 29, 28)),
            W(i(0x2b, 16, 29, 24)),
            W(i(0x2b, 17, 29, 20)),
            W(mov(16, 4)),
            W(JAL),
            W(0),
            W(mov(17, 2)),
            Branch(5, 16, 0, "have"),
            W(0),
            W(i(0x0f, 14, 0, -0x7ffd)),
            W(i(0x23, 16, 14, 0x1234)),
            Label("have"),
            W(i(0x25, 15, 16, 16)),
            W(i(9, 1, 0, 1)),
            Branch(4, 15, 1, "dequeued"),
            W(0),
            W(i(0x23, 4, 16, 8)),
            W(JAL),
            W(mov(5, 16)),
            Label("dequeued"),
            W(i(0x0f, 24, 0, -0x7ffd)),
            W(i(0x23, 24, 24, 0x1238)),
            Branch(5, 24, 16, "walk"),
            W(0),
            W(i(0x23, 25, 16, 12)),
            W(i(0x0f, 1, 0, -0x7ffd)),
            Branch(4, 0, 0, "done"),
            W(HEAD_UNLINK),
            Label("walk"),
            W(mov(8, 24)),
            Label("loop"),
            W(i(0x23, 9, 8, 4)),
            W(SENTINEL),
            Branch(4, 9, 1, "done"),
            W(0),
            W(i(0x23, 10, 8, 12)),
            Branch(5, 10, 16, "next"),
            W(0),
            W(THREAD_LINK),
            Branch(4, 0, 0, "done"),
            W(INNER_UNLINK),
            Label("next"),
            Branch(4, 0, 0, "loop"),
            W(mov(8, 10)),
            Label("done"),
            W(i(0x0f, 12, 0, -0x7ffd)),
            W(i(0x23, 12, 12, 0x1234)),
            Branch(5, 16, 12, "restore"),
            W(0),
            W(JAL),
            W(0),
            Label("restore"),
            W(JAL),
            W(mov(4, 17)),
            W(i(0x23, 31, 29, 28)),
            W(i(0x23, 16, 29, 24)),
            W(i(0x23, 17, 29, 20)),
            W(JR_RA),
            W(i(9, 29, 29, 32)),
        ]
    }

    /// The same routine with `t` and the walk cursor spilled to the frame and
    /// reloaded at every use.
    fn destroy_thread_spilled() -> Vec<u32> {
        assemble(&[
            W(i(9, 29, 29, -32)),
            W(i(0x2b, 31, 29, 28)),
            W(i(0x2b, 4, 29, 32)),
            W(JAL),
            W(0),
            W(i(0x2b, 2, 29, 24)),
            W(i(0x23, 14, 29, 32)),
            Branch(5, 14, 0, "have"),
            W(0),
            W(i(0x0f, 15, 0, -0x7ffd)),
            W(i(0x23, 15, 15, 0x1234)),
            W(i(0x2b, 15, 29, 32)),
            Label("have"),
            W(i(0x23, 24, 29, 32)),
            W(i(0x25, 25, 24, 16)),
            W(i(9, 1, 0, 1)),
            Branch(4, 25, 1, "dequeued"),
            W(0),
            W(i(0x23, 8, 29, 32)),
            W(i(0x23, 4, 8, 8)),
            W(JAL),
            W(i(0x23, 5, 29, 32)),
            Label("dequeued"),
            W(i(0x0f, 9, 0, -0x7ffd)),
            W(i(0x23, 9, 9, 0x1238)),
            W(i(0x23, 10, 29, 32)),
            Branch(5, 9, 10, "walk"),
            W(0),
            W(i(0x23, 11, 29, 32)),
            W(i(0x23, 12, 11, 12)),
            W(i(0x0f, 1, 0, -0x7ffd)),
            Branch(4, 0, 0, "done"),
            W(i(0x2b, 12, 1, 0x1238)),
            Label("walk"),
            W(i(0x0f, 13, 0, -0x7ffd)),
            W(i(0x23, 13, 13, 0x1238)),
            W(i(0x2b, 13, 29, 20)),
            Label("loop"),
            W(i(0x23, 14, 29, 20)),
            W(i(0x23, 15, 14, 4)),
            W(SENTINEL),
            Branch(4, 15, 1, "done"),
            W(0),
            W(i(0x23, 24, 29, 20)),
            W(i(0x23, 25, 24, 12)),
            W(i(0x23, 8, 29, 32)),
            Branch(5, 25, 8, "next"),
            W(0),
            W(i(0x23, 9, 29, 32)),
            W(i(0x23, 10, 9, 12)),
            W(i(0x23, 11, 29, 20)),
            Branch(4, 0, 0, "done"),
            W(i(0x2b, 10, 11, 12)),
            Label("next"),
            W(i(0x23, 12, 29, 20)),
            W(i(0x23, 13, 12, 12)),
            Branch(4, 0, 0, "loop"),
            W(i(0x2b, 13, 29, 20)),
            Label("done"),
            W(i(0x23, 14, 29, 32)),
            W(i(0x0f, 15, 0, -0x7ffd)),
            W(i(0x23, 15, 15, 0x1234)),
            Branch(5, 14, 15, "restore"),
            W(0),
            W(JAL),
            W(0),
            Label("restore"),
            W(JAL),
            W(i(0x23, 4, 29, 24)),
            W(i(0x23, 31, 29, 28)),
            W(JR_RA),
            W(i(9, 29, 29, 32)),
        ])
    }

    fn padded(words: Vec<u32>) -> Vec<u32> {
        let mut image = vec![0u32; 8];
        image.extend(words);
        image.extend([0u32; 8]);
        image
    }

    #[test]
    fn os_destroy_thread_is_recognized_register_resident_and_spilled() {
        use super::super::destroy_thread::is_destroy_thread;
        for (case, words) in [
            ("register-resident", destroy_thread()),
            ("spilled", destroy_thread_spilled()),
        ] {
            assert!(is_destroy_thread(&words), "{case}");
            assert_eq!(
                guest_only_kernel_routines(&padded(words)),
                [GuestOnlyKernelRoutine::OsDestroyThread],
                "{case}"
            );
        }
    }

    fn replace_items(items: &mut [Item], from: &[Item], to: &[Item]) {
        let at = items
            .windows(from.len())
            .position(|window| window == from)
            .unwrap();
        items[at..at + from.len()].copy_from_slice(to);
    }

    #[test]
    fn os_destroy_thread_is_recognized_in_other_compiler_shapes() {
        use super::super::destroy_thread::is_destroy_thread;
        let mut reused = destroy_thread_items();
        replace_items(
            &mut reused,
            &[W(i(0x0f, 14, 0, -0x7ffd)), W(i(0x23, 16, 14, 0x1234))],
            &[W(i(0x0f, 16, 0, -0x7ffd)), W(i(0x23, 16, 16, 0x1234))],
        );
        assert!(
            is_destroy_thread(&assemble(&reused)),
            "the running-thread default built in the thread's own register"
        );
        let mut likely = destroy_thread_items();
        replace_items(&mut likely, &[W(SENTINEL)], &[W(0)]);
        replace_items(
            &mut likely,
            &[Branch(5, 24, 16, "walk"), W(0)],
            &[Branch(0x15, 24, 16, "walk"), W(SENTINEL)],
        );
        assert!(
            is_destroy_thread(&assemble(&likely)),
            "the sentinel hoisted into a bnel delay slot the head path overwrites"
        );
    }

    #[test]
    fn os_destroy_thread_requires_the_active_list_unlink() {
        use super::super::destroy_thread::is_destroy_thread;
        let words = destroy_thread();
        let replaced = |from: u32, to: u32| {
            let mut wrong = words.clone();
            let at = wrong.iter().position(|&w| w == from).unwrap();
            wrong[at] = to;
            wrong
        };
        for (case, wrong) in [
            (
                "the walk has no -1 sentinel",
                replaced(SENTINEL, i(9, 1, 0, 0)),
            ),
            (
                "the predecessor's next (+0) is written, as __osDequeueThread does",
                replaced(INNER_UNLINK, i(0x2b, 11, 8, 0)),
            ),
            (
                "the head takes the thread, as osCreateThread links it",
                replaced(HEAD_UNLINK, i(0x2b, 16, 1, 0x1238)),
            ),
            (
                "the predecessor's own link is stored back",
                replaced(THREAD_LINK, i(0x23, 11, 8, 12)),
            ),
        ] {
            assert!(!is_destroy_thread(&wrong), "accepted: {case}");
        }
    }

    #[test]
    fn other_kernel_routines_are_not_os_destroy_thread() {
        let (words, _, _) = super::external_reference_fallback::wm_block_15_image();
        assert!(!guest_destroy_thread_present(&words));
        for spilled in [false, true] {
            assert_eq!(
                guest_only_kernel_routines(&padded(super::os_jam_mesg::jam_mesg(spilled))),
                [GuestOnlyKernelRoutine::OsJamMesg],
                "spilled={spilled}"
            );
        }
    }
}
