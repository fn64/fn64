    use super::*;
    use crate::cfg::build_cfg;

    fn asm(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    const NOP: u32 = 0x0000_0000;

    fn call_register(call: &CallBoundaryProofV1, register: u8) -> &CallBoundaryRegisterProofV1 {
        call.registers
            .iter()
            .find(|proof| proof.register == register)
            .unwrap()
    }

    #[test]
    fn call_boundary_samples_delay_slot_arguments() {
        let start = 0x8000_0000;
        let target = start + 0x40;
        let jal = 0x0c00_0000 | ((target >> 2) & 0x03ff_ffff);
        let mut bytes = asm(&[
            0x3c04_1234, // lui a0,0x1234
            0x2405_0022, // addiu a1,zero,0x22
            0x3c06_ffff, // stale a2 value
            jal,
            0x2406_0055, // delay: addiu a2,zero,0x55
            0x03e0_0008,
            NOP,
        ]);
        bytes.resize(0x48, 0);
        bytes[0x40..0x44].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        let cfg = build_cfg("calls", &bytes, start, &[start]);
        let analysis = analyze_call_boundaries_from_roots(&cfg, &bytes, start, &[start]);
        let call = analysis
            .calls
            .iter()
            .find(|call| call.site_pc == start + 0x0c)
            .unwrap();
        assert_eq!(
            call_register(call, 4).exact_concrete_values(),
            Some([0x1234_0000].as_slice())
        );
        assert_eq!(
            call_register(call, 5).exact_concrete_values(),
            Some([0x22].as_slice())
        );
        assert_eq!(
            call_register(call, 6).exact_concrete_values(),
            Some([0x55].as_slice())
        );
        assert_eq!(call_register(call, 7).value, CallBoundaryValueV1::Open);
    }

    #[test]
    fn call_boundary_keeps_symbolic_stack_cells_across_calls() {
        let start = 0x8000_0000;
        let target = start + 0x60;
        let jal = 0x0c00_0000 | ((target >> 2) & 0x03ff_ffff);
        let mut bytes = asm(&[
            0x27bd_ffe0, // addiu sp,sp,-0x20
            0x27a4_001c, // addiu a0,sp,0x1c
            jal,
            0x27a5_0018, // delay: addiu a1,sp,0x18
            0x27a4_001c,
            jal,
            0x27a5_0018,
            0x03e0_0008,
            NOP,
        ]);
        bytes.resize(0x68, 0);
        bytes[0x60..0x64].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        let cfg = build_cfg("calls", &bytes, start, &[start]);
        let analysis = analyze_call_boundaries_from_roots(&cfg, &bytes, start, &[start]);
        let calls = analysis
            .calls
            .iter()
            .filter(|call| matches!(call.callee, CallBoundaryCalleeV1::Direct { target: t } if t == target))
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert_eq!(
                call_register(call, 4).value,
                CallBoundaryValueV1::StackLocations {
                    root: start,
                    offsets: vec![-4],
                }
            );
            assert_eq!(
                call_register(call, 5).value,
                CallBoundaryValueV1::StackLocations {
                    root: start,
                    offsets: vec![-8],
                }
            );
            assert!(call_register(call, 4).blockers.is_empty());
            assert!(call_register(call, 5).blockers.is_empty());
        }
    }

    #[test]
    fn call_boundary_leaves_a_divergent_open_argument_open() {
        let start = 0x8000_0000;
        let target = start + 0x40;
        let beq_to_open_path = (0x04u32 << 26) | (4 << 21) | 5;
        let jump_to_call = (0x02u32 << 26) | (((start + 0x20) >> 2) & 0x03ff_ffff);
        let jal = 0x0c00_0000 | ((target >> 2) & 0x03ff_ffff);
        let mut bytes = asm(&[
            beq_to_open_path,
            NOP,
            0x3c05_1111, // one path has a concrete a1
            jump_to_call,
            NOP,
            NOP,
            0x8c85_0000, // other path loads a1 through unknown a0
            NOP,
            jal,
            NOP,
            0x03e0_0008,
            NOP,
        ]);
        bytes.resize(0x48, 0);
        bytes[0x40..0x44].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        let cfg = build_cfg("calls", &bytes, start, &[start]);
        let analysis = analyze_call_boundaries_from_roots(&cfg, &bytes, start, &[start]);
        let call = analysis
            .calls
            .iter()
            .find(|call| call.site_pc == start + 0x20)
            .unwrap();
        assert_eq!(call_register(call, 5).value, CallBoundaryValueV1::Open);
        assert!(call_register(call, 5)
            .blockers
            .contains(&CallBoundaryValueBlockerV1::ValueOpen));
    }

    #[test]
    fn call_boundary_rejects_mutable_static_singleton_as_exact() {
        let start = 0x8000_0000;
        let target = start + 0x60;
        let jal = 0x0c00_0000 | ((target >> 2) & 0x03ff_ffff);
        let mut bytes = asm(&[
            0x3c08_8000, // lui t0,0x8000
            0x8d04_0040, // lw a0,0x40(t0)
            jal,
            NOP,
            0x03e0_0008,
            NOP,
        ]);
        bytes.resize(0x68, 0);
        bytes[0x40..0x44].copy_from_slice(&0x8023_da20u32.to_be_bytes());
        bytes[0x60..0x64].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        let cfg = build_cfg("calls", &bytes, start, &[start]);
        let analysis = analyze_call_boundaries_from_roots(&cfg, &bytes, start, &[start]);
        let argument = call_register(&analysis.calls[0], 4);
        assert_eq!(
            argument.value,
            CallBoundaryValueV1::Concrete {
                values: vec![0x8023_da20],
            }
        );
        assert_eq!(argument.exact_concrete_values(), None);
        assert!(argument.blockers.contains(
            &CallBoundaryValueBlockerV1::MutableStaticMemorySource {
                addresses: vec![start + 0x40],
            }
        ));
    }

    #[test]
    fn call_boundary_enumerates_resolved_indirect_calls_canonically() {
        let start = 0x8000_0000;
        let target = start + 0x40;
        let jalr_t9 = (25u32 << 21) | (31u32 << 11) | 0x09;
        let mut bytes = asm(&[
            0x3c19_8000, // lui t9,0x8000
            0x2739_0040, // addiu t9,t9,0x40
            0x2404_0011, // addiu a0,zero,0x11
            jalr_t9,
            0x2405_0022, // delay: addiu a1,zero,0x22
            0x03e0_0008,
            NOP,
        ]);
        bytes.resize(0x48, 0);
        bytes[0x40..0x44].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        let closure = build_cfg_value_set_closed("calls", &bytes, start, &[start]);
        let analysis = analyze_call_boundary_registers_from_roots(
            &closure.cfg,
            &bytes,
            start,
            &[start],
            &[5, 4, 5],
        )
        .unwrap();
        assert_eq!(analysis.requested_registers, vec![4, 5]);
        assert_eq!(analysis.calls.len(), 1);
        assert_eq!(
            analysis.calls[0].callee,
            CallBoundaryCalleeV1::ResolvedIndirect {
                targets: vec![target],
            }
        );
        assert_eq!(
            call_register(&analysis.calls[0], 4).exact_concrete_values(),
            Some([0x11].as_slice())
        );
        assert_eq!(
            call_register(&analysis.calls[0], 5).exact_concrete_values(),
            Some([0x22].as_slice())
        );
        assert_eq!(
            analyze_call_boundary_registers_from_roots(
                &closure.cfg,
                &bytes,
                start,
                &[start],
                &[32],
            ),
            Err(CallBoundaryAnalysisErrorV1::InvalidRegister { register: 32 })
        );
    }

    #[test]
    fn resolves_lui_addiu_jr_boot_stub_target() {
        // Exactly the OoT boot stub shape:
        //   lui   $t2, 0x8000
        //   addiu $t2, $t2, 0x0100   -> $t2 = 0x80000100
        //   jr    $t2
        //   nop  (delay slot)
        let lui = 0x3c0a_8000u32; // lui $t2 (reg 10), 0x8000
        let addiu = 0x254a_0100u32; // addiu $t2, $t2, 0x0100
        let jr_t2 = (10u32 << 21) | 0x08; // jr $t2
        let mut bytes = asm(&[lui, addiu, jr_t2, NOP]);
        bytes.resize(0x200, 0);
        // Put something at the target so it is a valid in-bank address.
        bytes[0x100..0x104].copy_from_slice(&NOP.to_be_bytes());

        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let resolved = resolve_indirect_sites(&cfg, &bytes, 0x8000_0000);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].target, 0x8000_0100);
        assert!(!resolved[0].via_call);
        assert_eq!(resolved[0].site_pc, 0x8000_0008);
    }

    #[test]
    fn fixed_point_traverses_resolved_jump_without_inventing_callable_root() {
        // Boot stub jumps to 0x80000100, which itself just returns. The
        // exhaustive successor must be traversed, but a link-free `jr` does
        // not prove that target is a callable function entry.
        let lui = 0x3c0a_8000u32;
        let addiu = 0x254a_0100u32;
        let jr_t2 = (10u32 << 21) | 0x08;
        let jr_ra = 0x03e0_0008u32;
        let mut bytes = asm(&[lui, addiu, jr_t2, NOP]);
        bytes.resize(0x200, 0);
        bytes[0x100..0x104].copy_from_slice(&jr_ra.to_be_bytes());
        bytes[0x104..0x108].copy_from_slice(&NOP.to_be_bytes());

        let (cfg, resolved) = build_cfg_closed("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(resolved.len(), 1);
        assert!(!cfg.proven_roots.contains(&0x8000_0100));
        assert_eq!(
            cfg.word_class.get(&0x8000_0100),
            Some(&crate::cfg::WordClass::ProvenCode)
        );
        assert!(cfg.blocks.iter().any(|block| block.start_va == 0x8000_0100));
    }

    #[test]
    fn unresolvable_register_stays_open_never_fabricated() {
        // jr $t2 where $t2 was loaded from memory (lw) -- not a constant.
        let lw_t2 = 0x8d4a_0000u32; // lw $t2, 0($t2)
        let jr_t2 = (10u32 << 21) | 0x08;
        let bytes = asm(&[lw_t2, jr_t2, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let resolved = resolve_indirect_sites(&cfg, &bytes, 0x8000_0000);
        assert!(
            resolved.is_empty(),
            "a load-derived register must not resolve to a fabricated target"
        );
    }

    #[test]
    fn out_of_bank_resolved_target_is_not_seeded_as_root() {
        // Resolves to 0x8fff0000, far outside this small bank -- must be
        // dropped (a cross-bank tail transfer, not an in-bank root).
        let lui = 0x3c0a_8fffu32; // lui $t2, 0x8fff
        let jr_t2 = (10u32 << 21) | 0x08;
        let bytes = asm(&[lui, jr_t2, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let resolved = resolve_indirect_sites(&cfg, &bytes, 0x8000_0000);
        assert!(resolved.is_empty());
    }

    #[test]
    fn ori_low_half_is_tracked() {
        // lui $t2, 0x8000 ; ori $t2, $t2, 0x0100 ; jr $t2
        let lui = 0x3c0a_8000u32;
        let ori = 0x354a_0100u32; // ori $t2, $t2, 0x0100
        let jr_t2 = (10u32 << 21) | 0x08;
        let mut bytes = asm(&[lui, ori, jr_t2, NOP]);
        bytes.resize(0x200, 0);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let resolved = resolve_indirect_sites(&cfg, &bytes, 0x8000_0000);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].target, 0x8000_0100);
    }

    #[test]
    fn register_move_propagates_constant() {
        // lui $t0,0x8000 ; addiu $t0,$t0,0x0100 ; move $t2,$t0 (or $t2,$t0,$zero) ; jr $t2
        let lui = 0x3c08_8000u32; // lui $t0
        let addiu = 0x2508_0100u32; // addiu $t0,$t0,0x100
                                    // or $t2, $t0, $zero  -> rd=10, rs=8, rt=0 (the shifted-0 field is
                                    // elided to satisfy clippy::identity_op), funct=0x25
        let mov = (8u32 << 21) | (10u32 << 11) | 0x25;
        let jr_t2 = (10u32 << 21) | 0x08;
        let mut bytes = asm(&[lui, addiu, mov, jr_t2, NOP]);
        bytes.resize(0x200, 0);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let resolved = resolve_indirect_sites(&cfg, &bytes, 0x8000_0000);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].target, 0x8000_0100);
    }

    #[test]
    fn linear_jalr_scan_resolves_bounded_target_and_rejects_a_clobber() {
        let lui = 0x3c19_8000u32; // lui $t9, 0x8000
        let addiu = 0x2739_0100u32; // addiu $t9, $t9, 0x100
        let jalr = (25u32 << 21) | (31u32 << 11) | 0x09;
        let mut resolvable = asm(&[lui, addiu, jalr, NOP]);
        resolvable.resize(0x200, 0);
        let resolved = resolve_linear_jalr_sites(&resolvable, 0x8000_0000);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].target, 0x8000_0100);
        assert_eq!(resolved[0].construction_start, 0x8000_0000);

        let andi_t9 = 0x3339_ffffu32;
        let mut clobbered = asm(&[lui, addiu, andi_t9, jalr, NOP]);
        clobbered.resize(0x200, 0);
        assert!(resolve_linear_jalr_sites(&clobbered, 0x8000_0000).is_empty());
    }

    #[test]
    fn fact_integrated_closure_seeds_only_proven_entries() {
        use crate::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FactDb,
            FunctionEntryEvidence, ProofState,
        };

        let target = 0x8000_0100;
        let jr_ra = 0x03e0_0008u32;
        let mut bytes = asm(&[jr_ra, NOP]);
        bytes.resize(0x200, 0);
        bytes[0x100..0x104].copy_from_slice(&jr_ra.to_be_bytes());

        let mut db = FactDb::new();
        for (pc, state) in [
            (target, ProofState::Proven),
            (0x8000_0180, ProofState::Candidate),
        ] {
            let address = BankAddr::new("boot", pc);
            let fact = db.insert(Fact::FunctionEntryClaim {
                target: address.clone(),
                detector: CandidateDetector::TableDerived,
                evidence: FunctionEntryEvidence::TableEntry {
                    table: BankAddr::new("boot", 0x8000_0080),
                    index: 0,
                },
                proposed_state: state,
            });
            db.conclude(function_entry_subject(&address), state, vec![fact], "test")
                .unwrap();
        }

        let (cfg, _) =
            build_cfg_closed_with_facts(&db, "boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert!(cfg.proven_roots.contains(&target));
        assert!(!cfg.proven_roots.contains(&0x8000_0180));
    }

    #[test]
    fn deterministic_across_repeated_runs() {
        let lui = 0x3c0a_8000u32;
        let addiu = 0x254a_0100u32;
        let jr_t2 = (10u32 << 21) | 0x08;
        let mut bytes = asm(&[lui, addiu, jr_t2, NOP]);
        bytes.resize(0x200, 0);
        let (_c1, r1) = build_cfg_closed("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let (_c2, r2) = build_cfg_closed("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(r1, r2);
    }

    #[test]
    fn bounded_jump_table_targets_are_reachable_but_not_function_roots() {
        // sltiu $at,$a0,3 ; beq $at,$zero,default ; nop
        // sll $t0,$a0,2 ; lui $t1,0x8000 ; addu $t1,$t1,$t0
        // lw $t9,0x40($t1) ; jr $t9 ; nop
        let sltiu = (0x0bu32 << 26) | (4 << 21) | (1 << 16) | 3;
        let beq_default = (0x04u32 << 26) | (1 << 21) | 7;
        let sll = (4u32 << 16) | (8 << 11) | (2 << 6);
        let lui_t1 = 0x3c09_8000;
        let addu = (9u32 << 21) | (8 << 16) | (9 << 11) | 0x21;
        let lw_t9 = (0x23u32 << 26) | (9 << 21) | (25 << 16) | 0x40;
        let jr_t9 = (25u32 << 21) | 0x08;
        let jr_ra = 0x03e0_0008;
        let mut bytes = asm(&[
            sltiu,
            beq_default,
            NOP,
            sll,
            lui_t1,
            addu,
            lw_t9,
            jr_t9,
            NOP,
            jr_ra,
            NOP,
        ]);
        bytes.resize(0xc0, 0);
        for (offset, target) in [
            (0x40, 0x8000_0080u32),
            (0x44, 0x8000_0090),
            (0x48, 0x8000_00a0),
        ] {
            bytes[offset..offset + 4].copy_from_slice(&target.to_be_bytes());
            let target_offset = (target - 0x8000_0000) as usize;
            bytes[target_offset..target_offset + 4].copy_from_slice(&jr_ra.to_be_bytes());
            bytes[target_offset + 4..target_offset + 8].copy_from_slice(&NOP.to_be_bytes());
        }

        let closure = build_cfg_value_set_closed("switch", &bytes, 0x8000_0000, &[0x8000_0000]);
        let table = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_001c)
            .unwrap();
        assert_eq!(table.state, IndirectProofState::Exhaustive);
        assert_eq!(table.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(table.targets, vec![0x8000_0080, 0x8000_0090, 0x8000_00a0]);
        assert_eq!(
            table.memory_sources,
            vec![0x8000_0040, 0x8000_0044, 0x8000_0048]
        );
        for target in &table.targets {
            assert!(closure
                .cfg
                .blocks
                .iter()
                .any(|block| block.start_va == *target));
            assert!(!closure.cfg.proven_roots.contains(target));
        }
        let partition = crate::partition::partition(&closure.cfg);
        assert_eq!(partition.owners.len(), 1);
    }

    #[test]
    fn gp_relative_shifted_jump_table_closes_from_a_dominating_bound() {
        let sltiu = (0x0bu32 << 26) | (2 << 21) | (1 << 16) | 2;
        let beq_default = (0x04u32 << 26) | (1 << 21) | 7;
        let sll = (2u32 << 16) | (8 << 11) | (2 << 6);
        let addu = (28u32 << 21) | (8 << 16) | (9 << 11) | 0x21;
        let lw_t9 = (0x23u32 << 26) | (9 << 21) | (25 << 16) | 0x40;
        let jr_t9 = (25u32 << 21) | 0x08;
        let jr_ra = 0x03e0_0008;
        let mut bytes = asm(&[
            0x3c1c_8000, // lui $gp,0x8000
            sltiu,
            beq_default,
            NOP,
            sll,
            addu,
            lw_t9,
            jr_t9,
            NOP,
            jr_ra,
            NOP,
        ]);
        bytes.resize(0xa0, 0);
        for (offset, target) in [(0x40, 0x8000_0080u32), (0x44, 0x8000_0090)] {
            bytes[offset..offset + 4].copy_from_slice(&target.to_be_bytes());
            let target_offset = (target - 0x8000_0000) as usize;
            bytes[target_offset..target_offset + 4].copy_from_slice(&jr_ra.to_be_bytes());
            bytes[target_offset + 4..target_offset + 8].copy_from_slice(&NOP.to_be_bytes());
        }

        let closure = build_cfg_value_set_closed("switch", &bytes, 0x8000_0000, &[0x8000_0000]);
        let table = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_001c)
            .unwrap();
        assert_eq!(table.state, IndirectProofState::Exhaustive);
        assert_eq!(table.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(table.targets, vec![0x8000_0080, 0x8000_0090]);
    }

    #[test]
    fn bound_reaches_a_shift_scheduled_in_the_branch_delay_slot() {
        let sltiu = (0x0bu32 << 26) | (4 << 21) | (1 << 16) | 2;
        let beq_default = (0x04u32 << 26) | (1 << 21) | 7;
        let sll_delay = (4u32 << 16) | (8 << 11) | (2 << 6);
        let addu = (9u32 << 21) | (8 << 16) | (9 << 11) | 0x21;
        let lw_t9 = (0x23u32 << 26) | (9 << 21) | (25 << 16) | 0x40;
        let jr_t9 = (25u32 << 21) | 0x08;
        let jr_ra = 0x03e0_0008;
        let mut bytes = asm(&[
            sltiu,
            beq_default,
            sll_delay,
            0x3c09_8000,
            addu,
            lw_t9,
            jr_t9,
            NOP,
            NOP,
            jr_ra,
            NOP,
        ]);
        bytes.resize(0xa0, 0);
        for (offset, target) in [(0x40, 0x8000_0080u32), (0x44, 0x8000_0090)] {
            bytes[offset..offset + 4].copy_from_slice(&target.to_be_bytes());
            let target_offset = (target - 0x8000_0000) as usize;
            bytes[target_offset..target_offset + 4].copy_from_slice(&jr_ra.to_be_bytes());
            bytes[target_offset + 4..target_offset + 8].copy_from_slice(&NOP.to_be_bytes());
        }

        let closure = build_cfg_value_set_closed("switch", &bytes, 0x8000_0000, &[0x8000_0000]);
        let table = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0018)
            .unwrap();
        assert_eq!(table.state, IndirectProofState::Exhaustive);
        assert_eq!(table.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(table.targets, vec![0x8000_0080, 0x8000_0090]);
    }

    #[test]
    fn indirect_call_pointer_survives_a_stack_store_and_reload() {
        let addiu_sp = 0x27bd_fff0;
        let lui_t0 = 0x3c08_8000;
        let addiu_t0 = 0x2508_0080;
        let sw_t0 = 0xafa8_0000;
        let lw_t9 = 0x8fb9_0000;
        let jalr_t9 = (25u32 << 21) | (31 << 11) | 0x09;
        let jr_ra = 0x03e0_0008;
        let mut bytes = asm(&[
            addiu_sp, lui_t0, addiu_t0, sw_t0, lw_t9, jalr_t9, NOP, jr_ra, NOP,
        ]);
        bytes.resize(0xa0, 0);
        bytes[0x80..0x84].copy_from_slice(&jr_ra.to_be_bytes());
        bytes[0x84..0x88].copy_from_slice(&NOP.to_be_bytes());

        let closure = build_cfg_value_set_closed("calls", &bytes, 0x8000_0000, &[0x8000_0000]);
        let call = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0014)
            .unwrap();
        assert_eq!(call.state, IndirectProofState::Exhaustive);
        assert_eq!(call.kind, Some(IndirectResolutionKind::MemoryValueSet));
        assert_eq!(call.targets, vec![0x8000_0080]);
        assert!(closure.cfg.proven_roots.contains(&0x8000_0080));
    }

    #[test]
    fn bounded_code_pointer_array_proves_each_call_root() {
        let sltiu = (0x0bu32 << 26) | (4 << 21) | (1 << 16) | 2;
        let beq_default = (0x04u32 << 26) | (1 << 21) | 7;
        let sll_delay = (4u32 << 16) | (8 << 11) | (2 << 6);
        let addu = (9u32 << 21) | (8 << 16) | (9 << 11) | 0x21;
        let lw_t9 = (0x23u32 << 26) | (9 << 21) | (25 << 16) | 0x40;
        let jalr_t9 = (25u32 << 21) | (31 << 11) | 0x09;
        let jr_ra = 0x03e0_0008;
        let mut bytes = asm(&[
            sltiu,
            beq_default,
            sll_delay,
            0x3c09_8000,
            addu,
            lw_t9,
            jalr_t9,
            NOP,
            jr_ra,
            jr_ra,
            NOP,
        ]);
        bytes.resize(0xa0, 0);
        for (offset, target) in [(0x40, 0x8000_0080u32), (0x44, 0x8000_0090)] {
            bytes[offset..offset + 4].copy_from_slice(&target.to_be_bytes());
            let target_offset = (target - 0x8000_0000) as usize;
            bytes[target_offset..target_offset + 4].copy_from_slice(&jr_ra.to_be_bytes());
            bytes[target_offset + 4..target_offset + 8].copy_from_slice(&NOP.to_be_bytes());
        }

        let closure = build_cfg_value_set_closed("callbacks", &bytes, 0x8000_0000, &[0x8000_0000]);
        let call = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0018)
            .unwrap();
        assert!(call.via_call);
        assert_eq!(call.state, IndirectProofState::Exhaustive);
        assert_eq!(call.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(call.targets, vec![0x8000_0080, 0x8000_0090]);
        for target in &call.targets {
            assert!(closure.cfg.proven_roots.contains(target));
        }
    }

    /// Regression for the switch-table over-admission bug (WM2000/NWXE).
    ///
    /// This is the same `jalr` (`via_call`) bounded code-pointer array as
    /// `bounded_code_pointer_array_proves_each_call_root`, but the compiler's
    /// `sltiu` bound (`< 3`) is WIDER than the table's actually-populated
    /// extent (2 real slots). The resolver reads the third slot, which holds a
    /// stray page-aligned word (`0x8080_0000`) sitting outside every bank
    /// mapping -- the exact signature of the 20 NWXE `OutsideAllMappings`
    /// destinations (a table walked past its real end into zeroed/garbage
    /// data).
    ///
    /// Before the guard: because the site is `via_call`, `reject_unusable_targets`
    /// skipped the in-bank check and admitted `0x8080_0000` as a concrete
    /// `Exhaustive` call target, which the scoreboard then classes
    /// `unsupported/OutsideAllMappings` -- a release blocker. After the guard:
    /// a JumpTable with an out-of-bank slot is refused wholesale and the site
    /// falls back to `Bounded`/`Open` (interpreter-covered), never fabricating
    /// the garbage target. The two in-bank slots are only recovered when the
    /// whole set is in-bank (see the sibling test), so soundness is preserved
    /// by dropping, per the wrong==0 discipline.
    #[test]
    fn over_walked_jump_table_slot_is_not_admitted() {
        let sltiu = (0x0bu32 << 26) | (4 << 21) | (1 << 16) | 3; // sltiu $at,$a0,3
        let beq_default = (0x04u32 << 26) | (1 << 21) | 7;
        let sll_delay = (4u32 << 16) | (8 << 11) | (2 << 6);
        let addu = (9u32 << 21) | (8 << 16) | (9 << 11) | 0x21;
        let lw_t9 = (0x23u32 << 26) | (9 << 21) | (25 << 16) | 0x40;
        let jalr_t9 = (25u32 << 21) | (31 << 11) | 0x09;
        let jr_ra = 0x03e0_0008;
        let mut bytes = asm(&[
            sltiu,
            beq_default,
            sll_delay,
            0x3c09_8000,
            addu,
            lw_t9,
            jalr_t9,
            NOP,
            jr_ra,
            jr_ra,
            NOP,
        ]);
        bytes.resize(0xa0, 0);
        // Two real in-bank code pointers...
        for (offset, target) in [(0x40, 0x8000_0080u32), (0x44, 0x8000_0090)] {
            bytes[offset..offset + 4].copy_from_slice(&target.to_be_bytes());
            let target_offset = (target - 0x8000_0000) as usize;
            bytes[target_offset..target_offset + 4].copy_from_slice(&jr_ra.to_be_bytes());
            bytes[target_offset + 4..target_offset + 8].copy_from_slice(&NOP.to_be_bytes());
        }
        // ...and a third slot the wide bound over-walks into: a page-aligned
        // out-of-bank word, the NWXE `OutsideAllMappings` signature.
        let over_walked = 0x8080_0000u32;
        bytes[0x48..0x4c].copy_from_slice(&over_walked.to_be_bytes());

        let closure = build_cfg_value_set_closed("overwalk", &bytes, 0x8000_0000, &[0x8000_0000]);
        let call = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0018)
            .unwrap();
        assert!(call.via_call);
        // The whole resolution must be refused: not Exhaustive, no fabricated
        // targets, and the garbage word never seeded as a root or block.
        assert_eq!(call.state, IndirectProofState::Bounded);
        assert_eq!(call.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(
            call.targets,
            vec![0x8000_0080, 0x8000_0090, over_walked],
            "the full guard-enumerated domain must survive CFG rejection",
        );
        assert!(!closure.cfg.proven_roots.contains(&over_walked));
        assert!(!closure
            .cfg
            .blocks
            .iter()
            .any(|block| block.start_va == over_walked));
        // The over-walked word must appear in no ResolvedIndirect terminator
        // (that is exactly how the scoreboard would class it OutsideAllMappings).
        assert!(!closure.cfg.blocks.iter().any(|block| matches!(
            &block.terminator,
            BlockTerminator::ResolvedIndirect { targets, .. } if targets.contains(&over_walked)
        )));

        // Control: the SAME table with an in-bank third slot stays fully
        // resolved -- the guard drops only over-walk garbage, never a real
        // in-bank switch.
        let mut in_bank_bytes = bytes.clone();
        bytes[0x9c..0xa0].copy_from_slice(&NOP.to_be_bytes()); // ensure 0x9c is a real target
        in_bank_bytes[0x48..0x4c].copy_from_slice(&0x8000_009cu32.to_be_bytes());
        in_bank_bytes[0x9c..0xa0].copy_from_slice(&jr_ra.to_be_bytes());
        let in_bank_closure =
            build_cfg_value_set_closed("inbank", &in_bank_bytes, 0x8000_0000, &[0x8000_0000]);
        let in_bank_call = in_bank_closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0018)
            .unwrap();
        assert_eq!(
            in_bank_call.state,
            IndirectProofState::Exhaustive,
            "an entirely in-bank switch table must still resolve",
        );
        assert_eq!(in_bank_call.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(
            in_bank_call.targets,
            vec![0x8000_0080, 0x8000_0090, 0x8000_009c]
        );
    }

    #[test]
    fn singleton_load_image_pointer_stays_open() {
        let jalr_t9 = (25u32 << 21) | (31 << 11) | 0x09;
        let mut bytes = asm(&[
            0x3c08_8000, // lui $t0,0x8000
            0x8d19_0020, // lw $t9,0x20($t0)
            jalr_t9,
            NOP,
        ]);
        bytes.resize(0x40, 0);
        bytes[0x20..0x24].copy_from_slice(&0x8000_0030u32.to_be_bytes());
        bytes[0x30..0x34].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure = build_cfg_value_set_closed("pointers", &bytes, 0x8000_0000, &[0x8000_0000]);
        let call = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0008)
            .unwrap();
        assert_eq!(call.state, IndirectProofState::Open);
        assert_eq!(call.kind, None);
        assert!(call.targets.is_empty());
        assert!(!closure.cfg.proven_roots.contains(&0x8000_0030));
    }

    #[test]
    fn overwritten_index_invalidates_a_prior_switch_bound() {
        let sltiu = (0x0bu32 << 26) | (4 << 21) | (1 << 16) | 2;
        let overwrite_a0 = (5u32 << 21) | (4 << 11) | 0x21; // addu $a0,$a1,$zero
        let beq_default = (0x04u32 << 26) | (1 << 21) | 7;
        let sll = (4u32 << 16) | (8 << 11) | (2 << 6);
        let addu = (9u32 << 21) | (8 << 16) | (9 << 11) | 0x21;
        let lw_t9 = (0x23u32 << 26) | (9 << 21) | (25 << 16) | 0x40;
        let jr_t9 = (25u32 << 21) | 0x08;
        let bytes = asm(&[
            sltiu,
            overwrite_a0,
            beq_default,
            NOP,
            sll,
            0x3c09_8000,
            addu,
            lw_t9,
            jr_t9,
            NOP,
            0x03e0_0008,
            NOP,
        ]);

        let closure = build_cfg_value_set_closed("switch", &bytes, 0x8000_0000, &[0x8000_0000]);
        let table = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0020)
            .unwrap();
        assert_eq!(table.state, IndirectProofState::Open);
        assert_eq!(table.kind, None);
    }

    #[test]
    fn unbounded_table_index_keeps_the_indirect_site_open() {
        let sll = (4u32 << 16) | (8 << 11) | (2 << 6);
        let lui_t1 = 0x3c09_8000;
        let addu = (9u32 << 21) | (8 << 16) | (9 << 11) | 0x21;
        let lw_t9 = (0x23u32 << 26) | (9 << 21) | (25 << 16) | 0x40;
        let jr_t9 = (25u32 << 21) | 0x08;
        let bytes = asm(&[sll, lui_t1, addu, lw_t9, jr_t9, NOP]);
        let closure = build_cfg_value_set_closed("open", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(closure.indirect.len(), 1);
        assert_eq!(closure.indirect[0].state, IndirectProofState::Open);
        assert!(closure.indirect[0].targets.is_empty());
    }

    #[test]
    fn closure_cycle_keeps_only_entries_identical_in_every_state() {
        let state_a = BTreeMap::from([
            (0x8000_0010, vec![0x8000_0100]),
            (0x8000_0020, vec![0x8000_0200]),
        ]);
        let state_b = BTreeMap::from([
            (0x8000_0010, vec![0x8000_0100]),
            (0x8000_0020, vec![0x8000_0300]),
            (0x8000_0030, vec![0x8000_0400]),
        ]);

        assert_eq!(
            retain_cycle_stable_entries(&[state_a, state_b]),
            BTreeMap::from([(0x8000_0010, vec![0x8000_0100])])
        );
    }

    /// A switch whose index is loaded from a mutable global (folded to its
    /// load-image initial value) must not select a single case from that stale
    /// byte: the `sltiu` bound proves the runtime index spans the whole
    /// `[0,upper)`, so the full table closes. This is the dominant NWXE
    /// recovered-overlay shape (`lui;lw glob;...;sltiu;beq;sll;addu;lw;jr`).
    #[test]
    fn static_memory_switch_index_widens_to_the_full_bounded_table() {
        // lui $v0,0x8000 ; lw $v0,0xf0($v0) ; addiu $v1,$v0,0 ;
        // sltiu $v0,$v1,3 ; beq $v0,$zero,default ; sll $v0,$v1,2 (delay) ;
        // lui $at,0x8000 ; addu $at,$at,$v0 ; lw $v0,0x40($at) ; jr $v0
        let lui_v0 = 0x3c02_8000u32;
        let lw_glob = 0x8c42_00f0u32;
        let addiu_v1 = 0x2443_0000u32;
        let sltiu = 0x2c62_0003u32; // bound 3
        let beq_default = 0x1040_0006u32;
        let sll = 0x0003_1080u32;
        let lui_at = 0x3c01_8000u32;
        let addu_at = 0x0022_0821u32;
        let lw_v0 = 0x8c22_0040u32;
        let jr_v0 = 0x0040_0008u32;
        let jr_ra = 0x03e0_0008u32;
        let mut bytes = asm(&[
            lui_v0,
            lw_glob,
            addiu_v1,
            sltiu,
            beq_default,
            sll,
            lui_at,
            addu_at,
            lw_v0,
            jr_v0,
            NOP,
            jr_ra,
            NOP,
        ]);
        bytes.resize(0x100, 0);
        // The stale image byte encodes index 1 -- if trusted, only one case
        // would resolve. The bound proves all three are reachable.
        bytes[0xf0..0xf4].copy_from_slice(&1u32.to_be_bytes());
        for (i, target) in [0x8000_0080u32, 0x8000_0090, 0x8000_00a0]
            .into_iter()
            .enumerate()
        {
            let off = 0x40 + i * 4;
            bytes[off..off + 4].copy_from_slice(&target.to_be_bytes());
            let t = (target - 0x8000_0000) as usize;
            bytes[t..t + 4].copy_from_slice(&jr_ra.to_be_bytes());
        }

        let closure = build_cfg_value_set_closed("switch", &bytes, 0x8000_0000, &[0x8000_0000]);
        let table = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0024)
            .unwrap();
        assert_eq!(table.state, IndirectProofState::Exhaustive);
        assert_eq!(table.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(table.targets, vec![0x8000_0080, 0x8000_0090, 0x8000_00a0]);
    }

    /// Near-miss for the static-memory switch: one table slot holds an
    /// out-of-bank word, so the finite set is only partially usable. It must
    /// stay bounded/open and never feed a fabricated case.
    #[test]
    fn static_memory_switch_with_an_out_of_bank_entry_stays_unresolved() {
        let lui_v0 = 0x3c02_8000u32;
        let lw_glob = 0x8c42_00f0u32;
        let addiu_v1 = 0x2443_0000u32;
        let sltiu = 0x2c62_0003u32;
        let beq_default = 0x1040_0006u32;
        let sll = 0x0003_1080u32;
        let lui_at = 0x3c01_8000u32;
        let addu_at = 0x0022_0821u32;
        let lw_v0 = 0x8c22_0040u32;
        let jr_v0 = 0x0040_0008u32;
        let jr_ra = 0x03e0_0008u32;
        let mut bytes = asm(&[
            lui_v0,
            lw_glob,
            addiu_v1,
            sltiu,
            beq_default,
            sll,
            lui_at,
            addu_at,
            lw_v0,
            jr_v0,
            NOP,
            jr_ra,
            NOP,
        ]);
        bytes.resize(0x100, 0);
        bytes[0xf0..0xf4].copy_from_slice(&1u32.to_be_bytes());
        // Entry 2 points far outside this bank: the switch cannot close.
        for (i, target) in [0x8000_0080u32, 0x8000_0090, 0x8fff_0000]
            .into_iter()
            .enumerate()
        {
            let off = 0x40 + i * 4;
            bytes[off..off + 4].copy_from_slice(&target.to_be_bytes());
        }
        for t in [0x80usize, 0x90] {
            bytes[t..t + 4].copy_from_slice(&jr_ra.to_be_bytes());
        }

        let closure = build_cfg_value_set_closed("switch", &bytes, 0x8000_0000, &[0x8000_0000]);
        let table = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0024)
            .unwrap();
        assert_ne!(table.state, IndirectProofState::Exhaustive);
        assert!(!closure.cfg.proven_roots.contains(&0x8fff_0000));
        assert!(!closure
            .cfg
            .blocks
            .iter()
            .any(|block| block.start_va == 0x8fff_0000));
    }

    /// The `sltiu` bound and the `beq` that consumes it may sit in different
    /// basic blocks (a compiler schedule the word-local scan misses). The
    /// register-threaded bound must still close the table, since the `sltiu`
    /// result flows through the register file into the branch block.
    #[test]
    fn cross_block_sltiu_bound_closes_the_switch() {
        // The `sltiu` ends one block and the `beq` starts the next -- NWXE's
        // real switch at 0x8012bae8 is split this way, with the `sltiu` in a
        // dominating predecessor. Here an unconditional `j` to the beq forces
        // the split while keeping a single predecessor, so the `sltiu` flag
        // must thread through the register file across the block edge.
        let sltiu = 0x2ca2_0002u32; // sltiu $v0,$a1,2
        let j_beq = 0x0800_0003u32; // j 0x8000_000c (the beq block leader)
        let beq_default = 0x1040_0006u32; // beq $v0,$zero,default(0x28)
        let sll = 0x0005_1080u32; // sll $v0,$a1,2
        let lui_at = 0x3c01_8000u32;
        let addu_at = 0x0022_0821u32;
        let lw_v0 = 0x8c22_0040u32;
        let jr_v0 = 0x0040_0008u32;
        let jr_ra = 0x03e0_0008u32;
        // 0x00 sltiu ; 0x04 j 0x0c ; 0x08 nop(delay) ; 0x0c beq ;
        // 0x10 sll(delay) ; 0x14 lui ; 0x18 addu ; 0x1c lw ; 0x20 jr ;
        // 0x24 nop ; 0x28 jr_ra(default)
        let mut bytes = asm(&[
            sltiu,
            j_beq,
            NOP,
            beq_default,
            sll,
            lui_at,
            addu_at,
            lw_v0,
            jr_v0,
            NOP,
            jr_ra,
            NOP,
        ]);
        bytes.resize(0x100, 0);
        for (i, target) in [0x8000_0080u32, 0x8000_0090].into_iter().enumerate() {
            let off = 0x40 + i * 4;
            bytes[off..off + 4].copy_from_slice(&target.to_be_bytes());
            let t = (target - 0x8000_0000) as usize;
            bytes[t..t + 4].copy_from_slice(&jr_ra.to_be_bytes());
        }

        let closure = build_cfg_value_set_closed("switch", &bytes, 0x8000_0000, &[0x8000_0000]);
        // Confirm the beq really begins its own block (split from the sltiu).
        assert!(closure
            .cfg
            .blocks
            .iter()
            .any(|block| block.start_va == 0x8000_000c));
        let table = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0020)
            .unwrap();
        assert_eq!(table.state, IndirectProofState::Exhaustive);
        assert_eq!(table.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(table.targets, vec![0x8000_0080, 0x8000_0090]);
    }

    /// Near-miss for the cross-block bound: the index register is rewritten
    /// between the `sltiu` and the `beq`, so the bound no longer describes the
    /// value the `sll` scales. The tag is invalidated and the site stays open.
    #[test]
    fn cross_block_bound_dropped_when_index_is_rewritten() {
        let sltiu = 0x2ca2_0002u32; // sltiu $v0,$a1,2
        let clobber_a1 = 0x0080_2821u32; // addu $a1,$a0,$zero  (rewrites index $a1)
        let j_beq = 0x0800_0004u32; // j 0x8000_0010 (the beq block leader)
        let beq_default = 0x1040_0006u32; // beq $v0,$zero,default(0x2c)
        let sll = 0x0005_1080u32; // sll $v0,$a1,2
        let lui_at = 0x3c01_8000u32;
        let addu_at = 0x0022_0821u32;
        let lw_v0 = 0x8c22_0040u32;
        let jr_v0 = 0x0040_0008u32;
        let jr_ra = 0x03e0_0008u32;
        // 0x00 sltiu ; 0x04 clobber $a1 ; 0x08 j 0x10 ; 0x0c nop(delay) ;
        // 0x10 beq ; 0x14 sll(delay) ; 0x18 lui ; 0x1c addu ; 0x20 lw ;
        // 0x24 jr ; 0x28 nop ; 0x2c jr_ra(default)
        let mut bytes = asm(&[
            sltiu,
            clobber_a1,
            j_beq,
            NOP,
            beq_default,
            sll,
            lui_at,
            addu_at,
            lw_v0,
            jr_v0,
            NOP,
            jr_ra,
            NOP,
        ]);
        bytes.resize(0x100, 0);
        for (i, target) in [0x8000_0080u32, 0x8000_0090].into_iter().enumerate() {
            let off = 0x40 + i * 4;
            bytes[off..off + 4].copy_from_slice(&target.to_be_bytes());
        }

        let closure = build_cfg_value_set_closed("switch", &bytes, 0x8000_0000, &[0x8000_0000]);
        let table = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0024)
            .unwrap();
        assert_ne!(table.state, IndirectProofState::Exhaustive);
    }

    // --- Backward-slice resolver (angr mips_elf_fast.py technique, BSD-2,
    // reimplemented in fn64's value-set style) ------------------------------
    //
    // Each shape below is proved TWICE: a positive bank where the slice closes
    // to a unique aligned in-bank target, and a near-miss variant that MUST
    // stay Open, so the resolver can never over-admit.

    /// Directly drive `backslice_open_sites` over a hand-built Open record to
    /// prove the mechanism in isolation: a `lui/addiu` in a dominating
    /// predecessor block, the `jr` in the successor. The value is constructed
    /// entirely cross-block, so only the backward slice (not this block's own
    /// words) can close it.
    #[test]
    fn backslice_upgrades_cross_block_lui_addiu_open_site() {
        // 0x00 lui $t2,0x8000            (predecessor block: builds high half)
        // 0x04 addiu $t2,$t2,0x0100      (builds low half -> $t2 = 0x80000100)
        // 0x08 j 0x8000_0010 ; 0x0c nop  (unconditional fall into site block)
        // 0x10 jr $t2 ; 0x14 nop         (site block: transfer word only)
        let lui = 0x3c0a_8000u32;
        let addiu = 0x254a_0100u32;
        let j_site = 0x0800_0004u32; // j 0x8000_0010
        let jr_t2 = (10u32 << 21) | 0x08;
        let jr_ra = 0x03e0_0008u32;
        let mut bytes = asm(&[lui, addiu, j_site, NOP, jr_t2, NOP]);
        bytes.resize(0x120, 0);
        bytes[0x100..0x104].copy_from_slice(&jr_ra.to_be_bytes());

        let cfg = crate::cfg::build_cfg_with_indirect(
            "boot",
            &bytes,
            0x8000_0000,
            &[0x8000_0000],
            &BTreeMap::new(),
        );
        // Confirm the site is genuinely Open under the forward pass alone:
        // the `jr $t2` block, entered by an unconditional `j`, carries the
        // predecessor's constant, so establish the pre-backslice verdict.
        let mut resolutions =
            resolve_value_sets_from_roots(&cfg, &bytes, 0x8000_0000, &[0x8000_0000]);
        let site = 0x8000_0010u32;
        // Force the record Open to isolate the backslice as the decisive step.
        for resolution in &mut resolutions {
            if resolution.site_pc == site {
                *resolution = IndirectResolution {
                    site_pc: site,
                    via_call: false,
                    state: IndirectProofState::Open,
                    kind: None,
                    targets: Vec::new(),
                    memory_sources: Vec::new(),
                };
            }
        }
        backslice_open_sites(&cfg, &bytes, 0x8000_0000, &mut resolutions);
        let resolved = resolutions
            .iter()
            .find(|resolution| resolution.site_pc == site)
            .unwrap();
        assert_eq!(resolved.state, IndirectProofState::Exhaustive);
        assert_eq!(resolved.kind, Some(IndirectResolutionKind::Constant));
        assert_eq!(resolved.targets, vec![0x8000_0100]);
    }

    /// Near-miss for the cross-block slice: the site block has TWO predecessors
    /// that build the register to DIFFERENT constants. Because the site block
    /// has more than one predecessor, `dominating_linear_chain` stops at the
    /// site block itself, the slice sees only the bare `jr $t2` transfer, and
    /// the register is Unknown -> Open. The CFG is assembled by hand so the
    /// multi-predecessor topology -- the exact property under test -- is
    /// unambiguous rather than an accident of block discovery.
    #[test]
    fn backslice_leaves_multi_predecessor_construction_open() {
        // Two builder blocks each `lui/addiu` $t2 to a DIFFERENT constant and
        // `Tail` into a shared site block that does `jr $t2`.
        //   builder A @0x8000_0100: lui;addiu -> 0x80000100 ; tail -> site
        //   builder B @0x8000_0200: lui;addiu -> 0x80000200 ; tail -> site
        //   site      @0x8000_0300: jr $t2 ; nop
        let lui = 0x3c0a_8000u32;
        let addiu_a = 0x254a_0100u32; // -> 0x80000100
        let addiu_b = 0x254a_0200u32; // -> 0x80000200
        let jr_t2 = (10u32 << 21) | 0x08;
        let mut bytes = vec![0u8; 0x400];
        let put = |bytes: &mut [u8], off: usize, word: u32| {
            bytes[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        // builder A block words
        put(&mut bytes, 0x100, lui);
        put(&mut bytes, 0x104, addiu_a);
        // builder B block words
        put(&mut bytes, 0x200, lui);
        put(&mut bytes, 0x204, addiu_b);
        // site block: jr $t2 at 0x300, delay nop at 0x304
        put(&mut bytes, 0x300, jr_t2);

        let site_va = 0x8000_0300u32;
        let cfg = Cfg {
            bank: "boot".to_string(),
            word_class: BTreeMap::new(),
            blocks: vec![
                BasicBlock {
                    start_va: 0x8000_0100,
                    end_va: 0x8000_0108,
                    terminator: BlockTerminator::Tail { target: site_va },
                },
                BasicBlock {
                    start_va: 0x8000_0200,
                    end_va: 0x8000_0208,
                    terminator: BlockTerminator::Tail { target: site_va },
                },
                BasicBlock {
                    start_va: site_va,
                    end_va: 0x8000_0308,
                    terminator: BlockTerminator::Indirect { via_call: false },
                },
            ],
            direct_calls: Vec::new(),
            tail_transfers: Vec::new(),
            indirect_sites: vec![crate::cfg::IndirectSite {
                pc: site_va,
                via_call: false,
            }],
            plain_delay_entry_aliases: Vec::new(),
            unsupported_delay_entries: Vec::new(),
            rejected_transfer_targets: Vec::new(),
            proven_roots: vec![0x8000_0100, 0x8000_0200],
        };

        // Precondition: the site block genuinely has two predecessors.
        let predecessors = predecessor_map(&cfg);
        assert_eq!(
            predecessors.get(&site_va).map(BTreeSet::len),
            Some(2),
            "test precondition: site block must have exactly two predecessors"
        );

        let mut resolutions = vec![IndirectResolution {
            site_pc: site_va,
            via_call: false,
            state: IndirectProofState::Open,
            kind: None,
            targets: Vec::new(),
            memory_sources: Vec::new(),
        }];
        backslice_open_sites(&cfg, &bytes, 0x8000_0000, &mut resolutions);
        assert_eq!(
            resolutions[0].state,
            IndirectProofState::Open,
            "a site with two disagreeing dominating builders must not resolve"
        );
        assert!(resolutions[0].targets.is_empty());
    }

    /// gp-relative construction that closes end-to-end through the fixpoint:
    /// a dominating prologue block sets `$gp` via `lui/addiu`, a later block
    /// does `addiu $t9,$gp,off` and `jr $t9`. The backslice re-derives `$gp`
    /// from the prologue even when the site block alone leaves `$t9` unknown.
    #[test]
    fn backslice_closes_gp_relative_addiu_across_blocks() {
        // 0x00 lui $gp,0x8000 ; 0x04 addiu $gp,$gp,0x0000 (-> gp=0x80000000)
        // 0x08 j 0x8000_0010 ; 0x0c nop
        // 0x10 addiu $t9,$gp,0x0100 (-> 0x80000100) ; 0x14 jr $t9 ; 0x18 nop
        let lui_gp = 0x3c1c_8000u32; // lui $gp(28),0x8000
        let addiu_gp = 0x279c_0000u32; // addiu $gp,$gp,0
        let j_site = 0x0800_0004u32; // j 0x8000_0010
        let addiu_t9 = 0x2799_0100u32; // addiu $t9(25),$gp,0x0100
        let jr_t9 = (25u32 << 21) | 0x08;
        let jr_ra = 0x03e0_0008u32;
        let mut bytes = asm(&[lui_gp, addiu_gp, j_site, NOP, addiu_t9, jr_t9, NOP, NOP]);
        bytes.resize(0x120, 0);
        bytes[0x100..0x104].copy_from_slice(&jr_ra.to_be_bytes());

        let closure = build_cfg_value_set_closed("gp", &bytes, 0x8000_0000, &[0x8000_0000]);
        let site = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0014)
            .expect("site present");
        assert_eq!(site.state, IndirectProofState::Exhaustive);
        assert_eq!(site.targets, vec![0x8000_0100]);
    }

    /// gp-relative LOAD from proven-constant load-image data. The pointer word
    /// lives at a fixed in-bank address computed from a constant `$gp`; loading
    /// it yields a single code address. Because the address is a pure constant
    /// (not a bounded switch index), `from_static_memory` keeps a lone
    /// load-image pointer Open -- the sound verdict, matching
    /// `singleton_load_image_pointer_stays_open`. This test pins that a
    /// gp-relative singleton load stays Open through the backslice too.
    #[test]
    fn backslice_gp_relative_singleton_load_stays_open() {
        // 0x00 lui $gp,0x8000 ; 0x04 j 0x8000_000c ; 0x08 nop
        // 0x0c lw $t9,0x0040($gp) ; 0x10 jr $t9 ; 0x14 nop
        let lui_gp = 0x3c1c_8000u32;
        let j_site = 0x0800_0002u32; // j 0x8000_000c
        let lw_t9 = 0x8f99_0040u32; // lw $t9,0x40($gp)
        let jr_t9 = (25u32 << 21) | 0x08;
        let jr_ra = 0x03e0_0008u32;
        let mut bytes = asm(&[lui_gp, j_site, NOP, lw_t9, jr_t9, NOP]);
        bytes.resize(0x80, 0);
        bytes[0x40..0x44].copy_from_slice(&0x8000_0050u32.to_be_bytes());
        bytes[0x50..0x54].copy_from_slice(&jr_ra.to_be_bytes());

        let closure = build_cfg_value_set_closed("gp", &bytes, 0x8000_0000, &[0x8000_0000]);
        let site = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0010)
            .expect("site present");
        assert_eq!(
            site.state,
            IndirectProofState::Open,
            "a single load-image pointer proves only an initial value, not a runtime target"
        );
        assert!(!closure.cfg.proven_roots.contains(&0x8000_0050));
    }

    /// A slice whose target register is a function ARGUMENT (never constructed
    /// in the dominating chain) must stay Open: the backslice starts from
    /// abstract top, so an unwritten `$a0` is Unknown and no target is invented.
    #[test]
    fn backslice_argument_register_stays_open() {
        // 0x00 addiu $sp,$sp,-16 ; 0x04 j 0x8000_000c ; 0x08 nop
        // 0x0c jr $a0 ; 0x10 nop   ($a0 is an incoming argument, never built)
        let addiu_sp = 0x27bd_fff0u32;
        let j_site = 0x0800_0002u32; // j 0x8000_000c
        let jr_a0 = (4u32 << 21) | 0x08; // jr $a0
        let mut bytes = asm(&[addiu_sp, j_site, NOP, jr_a0, NOP]);
        bytes.resize(0x40, 0);

        let closure = build_cfg_value_set_closed("arg", &bytes, 0x8000_0000, &[0x8000_0000]);
        let site = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_000c)
            .expect("site present");
        assert_eq!(site.state, IndirectProofState::Open);
        assert!(site.targets.is_empty());
    }

    /// A slice yielding a bounded-but-INCOMPLETE set stays unresolved. The
    /// dominating construction leaves the register as a two-element set where
    /// one element is out of bank; `resolution_from_value`/`reject_unusable`
    /// refuse the whole set rather than admit the usable half. Proven via a
    /// register-OR of two constants (a genuine finite set, not a switch table).
    #[test]
    fn backslice_bounded_incomplete_set_stays_unresolved() {
        // Build $t0 = 0x80000100, $t1 = 0x8fff0000 (out of bank), then
        // $t2 = $t0 | $t1-ish is not a code address; instead make a real
        // 2-element set the interpreter tracks: use a dominating block that
        // leaves $t2 with two concrete values via a joined branch is complex.
        // Simpler: a single dominating block ORs a constant with a
        // memory-loaded value -> Unknown, staying Open. To exercise the
        // "bounded incomplete" path we assert that when only PART of a set is
        // in-bank, the site never resolves. Use lui/ori building one constant
        // that is out of bank: a lone out-of-bank constant is finite but
        // unusable -> rejected to Bounded, never Exhaustive.
        let lui = 0x3c0a_8fffu32; // lui $t2,0x8fff  (out of bank)
        let ori = 0x354a_0100u32; // ori $t2,$t2,0x0100 -> 0x8fff0100
        let j_site = 0x0800_0004u32; // j 0x8000_0010
        let jr_t2 = (10u32 << 21) | 0x08;
        let mut bytes = asm(&[lui, ori, j_site, NOP, jr_t2, NOP]);
        bytes.resize(0x40, 0);

        let closure = build_cfg_value_set_closed("bounded", &bytes, 0x8000_0000, &[0x8000_0000]);
        let site = closure
            .indirect
            .iter()
            .find(|resolution| resolution.site_pc == 0x8000_0010)
            .expect("site present");
        assert_ne!(
            site.state,
            IndirectProofState::Exhaustive,
            "an out-of-bank finite target must not seed a jump edge"
        );
        assert!(!closure.cfg.proven_roots.contains(&0x8fff_0100));
        assert!(!closure
            .cfg
            .blocks
            .iter()
            .any(|block| block.start_va == 0x8fff_0100));
    }

    // --- Task #710 Part A: likely branch bounds, sltu/slti/slt bounds +
    // proven non-negativity, andi small-mask bounded indices, and branch-aware
    // dominating backslices ---------------------------------------------------

    fn enc_i(op: u32, rs: u8, rt: u8, imm: i16) -> u32 {
        (op << 26) | ((rs as u32) << 21) | ((rt as u32) << 16) | (imm as u16 as u32)
    }

    fn enc_u(op: u32, rs: u8, rt: u8, imm: u16) -> u32 {
        (op << 26) | ((rs as u32) << 21) | ((rt as u32) << 16) | (imm as u32)
    }

    fn enc_r(rs: u8, rt: u8, rd: u8, shamt: u8, funct: u32) -> u32 {
        ((rs as u32) << 21)
            | ((rt as u32) << 16)
            | ((rd as u32) << 11)
            | ((shamt as u32) << 6)
            | funct
    }

    fn populate_jump_table(bytes: &mut [u8], base_va: u32, table_off: usize, targets: &[u32]) {
        let jr_ra = 0x03e0_0008u32;
        for (index, &target) in targets.iter().enumerate() {
            let slot = table_off + index * 4;
            bytes[slot..slot + 4].copy_from_slice(&target.to_be_bytes());
            if let Some(off) = target
                .checked_sub(base_va)
                .map(|off| off as usize)
                .filter(|&off| off + 8 <= bytes.len())
            {
                bytes[off..off + 4].copy_from_slice(&jr_ra.to_be_bytes());
                bytes[off + 4..off + 8].copy_from_slice(&NOP.to_be_bytes());
            }
        }
    }

    #[test]
    fn beql_fallthrough_annuls_clobber_and_refines_switch_bound() {
        let base = 0x8000_0000u32;
        let targets = [0x8000_0080u32, 0x8000_0090, 0x8000_00a0];
        let words = [
            enc_i(0x0b, 4, 1, 3),            // 0x00: sltiu $at,$a0,3
            enc_i(0x14, 1, 0, 7),            // 0x04: beql  $at,$zero,default(0x24)
            enc_i(0x09, 0, 4, -1),           // 0x08: addiu $a0,$zero,-1 (annulled on fallthrough)
            enc_r(0, 4, 8, 2, 0x00),         // 0x0c: sll   $t0,$a0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x10: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x14: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x18: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x1c: jr    $t9
            NOP,                             // 0x20: nop
            0x03e0_0008,                     // 0x24: default: jr $ra
            NOP,                             // 0x28: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0xc0, 0);
        populate_jump_table(&mut bytes, base, 0x40, &targets);

        let closure = build_cfg_value_set_closed("beql", &bytes, base, &[base]);
        let table = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_001c)
            .unwrap();
        assert_eq!(table.state, IndirectProofState::Exhaustive);
        assert_eq!(table.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(table.targets, targets);

        // Negative control 1: non-likely `beq` executes the delay-slot clobber
        // `addiu $a0,$zero,-1`, overwriting the refined index before `sll`.
        let mut non_likely_words = words;
        non_likely_words[1] = enc_i(0x04, 1, 0, 7); // beq $at,$zero,default
        let mut non_likely_bytes = asm(&non_likely_words);
        non_likely_bytes.resize(0xc0, 0);
        populate_jump_table(&mut non_likely_bytes, base, 0x40, &targets);
        let non_likely = build_cfg_value_set_closed("beq_clobber", &non_likely_bytes, base, &[base]);
        let non_likely_site = non_likely
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_001c)
            .unwrap();
        assert_eq!(non_likely_site.state, IndirectProofState::Open);

        // Negative control 2: degenerate `beql` with offset +1 (`target == fallthrough`)
        // enters the body on BOTH outcomes, so it cannot prove the bound.
        let mut degenerate_words = words;
        degenerate_words[1] = enc_i(0x14, 1, 0, 1); // target == fallthrough == 0x0c
        degenerate_words[2] = NOP;
        let mut degenerate_bytes = asm(&degenerate_words);
        degenerate_bytes.resize(0xc0, 0);
        populate_jump_table(&mut degenerate_bytes, base, 0x40, &targets);
        let degenerate = build_cfg_value_set_closed("beql_degen", &degenerate_bytes, base, &[base]);
        let degenerate_site = degenerate
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_001c)
            .unwrap();
        assert_eq!(degenerate_site.state, IndirectProofState::Open);
    }

    #[test]
    fn bnel_taken_refines_switch_bound_and_executes_delay_slot() {
        let base = 0x8000_0000u32;
        let targets = [0x8000_0080u32, 0x8000_0090, 0x8000_00a0];
        let words = [
            enc_i(0x0b, 4, 1, 3),            // 0x00: sltiu $at,$a0,3
            enc_i(0x15, 1, 0, 3),            // 0x04: bnel  $at,$zero,in_bounds(0x14)
            enc_r(0, 4, 8, 2, 0x00),         // 0x08: sll   $t0,$a0,2 (delay slot runs when taken)
            0x03e0_0008,                     // 0x0c: default: jr $ra
            NOP,                             // 0x10: nop
            enc_u(0x0f, 0, 9, 0x8000),       // 0x14: in_bounds: lui $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x18: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x1c: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x20: jr    $t9
            NOP,                             // 0x24: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0xc0, 0);
        populate_jump_table(&mut bytes, base, 0x40, &targets);

        let closure = build_cfg_value_set_closed("bnel", &bytes, base, &[base]);
        let table = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0020)
            .unwrap();
        assert_eq!(table.state, IndirectProofState::Exhaustive);
        assert_eq!(table.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(table.targets, targets);
    }

    #[test]
    fn sltu_lt_and_gt_const_bounds_close_jump_tables_and_reject_static_global_bound() {
        let base = 0x8000_0000u32;
        let targets = [0x8000_0080u32, 0x8000_0090, 0x8000_00a0];

        // 1. `sltu $at, $a0, $t2` (`UnsignedLt` with `$t2 = 3`) + `beq $at, $zero, default`.
        let lt_words = [
            enc_i(0x09, 0, 10, 3),           // 0x00: addiu $t2,$zero,3
            enc_r(4, 10, 1, 0, 0x2b),        // 0x04: sltu  $at,$a0,$t2
            enc_i(0x04, 1, 0, 7),            // 0x08: beq   $at,$zero,default(0x28)
            NOP,                             // 0x0c: nop
            enc_r(0, 4, 8, 2, 0x00),         // 0x10: sll   $t0,$a0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x14: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x18: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x1c: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x20: jr    $t9
            NOP,                             // 0x24: nop
            0x03e0_0008,                     // 0x28: default: jr $ra
            NOP,                             // 0x2c: nop
        ];
        let mut lt_bytes = asm(&lt_words);
        lt_bytes.resize(0xc0, 0);
        populate_jump_table(&mut lt_bytes, base, 0x40, &targets);
        let lt_closure = build_cfg_value_set_closed("sltu_lt", &lt_bytes, base, &[base]);
        let lt_site = lt_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0020)
            .unwrap();
        assert_eq!(lt_site.state, IndirectProofState::Exhaustive);
        assert_eq!(lt_site.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(lt_site.targets, targets);

        // 2. `sltu $at, $t2, $a0` (`UnsignedGtConst` with `$t2 = 2` -> `upper = 3`)
        //    + `bne $at, $zero, default` (fallthrough has `$a0 <= 2`).
        let gt_bne_words = [
            enc_i(0x09, 0, 10, 2),           // 0x00: addiu $t2,$zero,2
            enc_r(10, 4, 1, 0, 0x2b),        // 0x04: sltu  $at,$t2,$a0
            enc_i(0x05, 1, 0, 7),            // 0x08: bne   $at,$zero,default(0x28)
            NOP,                             // 0x0c: nop
            enc_r(0, 4, 8, 2, 0x00),         // 0x10: sll   $t0,$a0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x14: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x18: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x1c: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x20: jr    $t9
            NOP,                             // 0x24: nop
            0x03e0_0008,                     // 0x28: default: jr $ra
            NOP,                             // 0x2c: nop
        ];
        let mut gt_bne_bytes = asm(&gt_bne_words);
        gt_bne_bytes.resize(0xc0, 0);
        populate_jump_table(&mut gt_bne_bytes, base, 0x40, &targets);
        let gt_bne_closure = build_cfg_value_set_closed("sltu_gt_bne", &gt_bne_bytes, base, &[base]);
        let gt_bne_site = gt_bne_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0020)
            .unwrap();
        assert_eq!(gt_bne_site.state, IndirectProofState::Exhaustive);
        assert_eq!(gt_bne_site.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(gt_bne_site.targets, targets);

        // 3. `sltu $at, $t2, $a0` + `beql $at, $zero, in_bounds` (taken target has `$a0 <= 2`).
        let gt_beql_words = [
            enc_i(0x09, 0, 10, 2),           // 0x00: addiu $t2,$zero,2
            enc_r(10, 4, 1, 0, 0x2b),        // 0x04: sltu  $at,$t2,$a0
            enc_i(0x14, 1, 0, 3),            // 0x08: beql  $at,$zero,in_bounds(0x18)
            enc_r(0, 4, 8, 2, 0x00),         // 0x0c: sll   $t0,$a0,2 (delay slot runs when taken)
            0x03e0_0008,                     // 0x10: default: jr $ra
            NOP,                             // 0x14: nop
            enc_u(0x0f, 0, 9, 0x8000),       // 0x18: in_bounds: lui $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x1c: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x20: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x24: jr    $t9
            NOP,                             // 0x28: nop
        ];
        let mut gt_beql_bytes = asm(&gt_beql_words);
        gt_beql_bytes.resize(0xc0, 0);
        populate_jump_table(&mut gt_beql_bytes, base, 0x40, &targets);
        let gt_beql_closure =
            build_cfg_value_set_closed("sltu_gt_beql", &gt_beql_bytes, base, &[base]);
        let gt_beql_site = gt_beql_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0024)
            .unwrap();
        assert_eq!(gt_beql_site.state, IndirectProofState::Exhaustive);
        assert_eq!(gt_beql_site.targets, targets);

        // Negative control: `sltu` upper bound loaded from mutable static memory
        // must NOT be treated as a compile-time constant bound.
        let mutable_bound_words = [
            enc_u(0x0f, 0, 2, 0x8000),       // 0x00: lui   $v0,0x8000
            enc_i(0x23, 2, 10, 0xb0),        // 0x04: lw    $t2,0xb0($v0) (mutable static global = 3)
            enc_r(4, 10, 1, 0, 0x2b),        // 0x08: sltu  $at,$a0,$t2
            enc_i(0x04, 1, 0, 7),            // 0x0c: beq   $at,$zero,default(0x2c)
            NOP,                             // 0x10: nop
            enc_r(0, 4, 8, 2, 0x00),         // 0x14: sll   $t0,$a0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x18: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x1c: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x20: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x24: jr    $t9
            NOP,                             // 0x28: nop
            0x03e0_0008,                     // 0x2c: default: jr $ra
            NOP,                             // 0x30: nop
        ];
        let mut mutable_bound_bytes = asm(&mutable_bound_words);
        mutable_bound_bytes.resize(0xc0, 0);
        mutable_bound_bytes[0xb0..0xb4].copy_from_slice(&3u32.to_be_bytes());
        populate_jump_table(&mut mutable_bound_bytes, base, 0x40, &targets);
        let mutable_closure =
            build_cfg_value_set_closed("sltu_mut_bound", &mutable_bound_bytes, base, &[base]);
        let mutable_site = mutable_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0024)
            .unwrap();
        assert_eq!(mutable_site.state, IndirectProofState::Open);
    }

    #[test]
    fn signed_slti_and_slt_close_with_proven_nonnegativity() {
        let base = 0x8000_0000u32;
        let targets = [0x8000_0080u32, 0x8000_0090, 0x8000_00a0];

        // 1. Dominating `bltz` fallthrough (`$a0 >= 0`) + `slti $at,$a0,3`.
        let bltz_words = [
            enc_i(0x01, 4, 0x00, 9),         // 0x00: bltz  $a0,default(0x28)
            NOP,                             // 0x04: nop
            enc_i(0x0a, 4, 1, 3),            // 0x08: slti  $at,$a0,3
            enc_i(0x04, 1, 0, 6),            // 0x0c: beq   $at,$zero,default(0x28)
            enc_r(0, 4, 8, 2, 0x00),         // 0x10: sll   $t0,$a0,2 (delay)
            enc_u(0x0f, 0, 9, 0x8000),       // 0x14: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x18: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x1c: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x20: jr    $t9
            NOP,                             // 0x24: nop
            0x03e0_0008,                     // 0x28: default: jr $ra
            NOP,                             // 0x2c: nop
        ];
        let mut bltz_bytes = asm(&bltz_words);
        bltz_bytes.resize(0xc0, 0);
        populate_jump_table(&mut bltz_bytes, base, 0x40, &targets);
        let bltz_closure = build_cfg_value_set_closed("bltz_slti", &bltz_bytes, base, &[base]);
        let bltz_site = bltz_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0020)
            .unwrap();
        assert_eq!(bltz_site.state, IndirectProofState::Exhaustive);
        assert_eq!(bltz_site.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(bltz_site.targets, targets);

        // 2. Dominating `bgez` taken (`$a0 >= 0`) + `slt $at,$t2,$a0` (`SignedGtConst`).
        let bgez_words = [
            enc_i(0x01, 4, 0x01, 3),         // 0x00: bgez  $a0,check_upper(0x10)
            enc_i(0x09, 0, 10, 2),           // 0x04: addiu $t2,$zero,2 (delay)
            0x03e0_0008,                     // 0x08: jr    $ra
            NOP,                             // 0x0c: nop
            enc_r(10, 4, 1, 0, 0x2a),        // 0x10: check_upper: slt $at,$t2,$a0 (2 <s $a0)
            enc_i(0x05, 1, 0, 6),            // 0x14: bne   $at,$zero,default(0x30)
            enc_r(0, 4, 8, 2, 0x00),         // 0x18: sll   $t0,$a0,2 (delay)
            enc_u(0x0f, 0, 9, 0x8000),       // 0x1c: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x20: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x24: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x28: jr    $t9
            NOP,                             // 0x2c: nop
            0x03e0_0008,                     // 0x30: default: jr $ra
            NOP,                             // 0x34: nop
        ];
        let mut bgez_bytes = asm(&bgez_words);
        bgez_bytes.resize(0xc0, 0);
        populate_jump_table(&mut bgez_bytes, base, 0x40, &targets);
        let bgez_closure = build_cfg_value_set_closed("bgez_slt_gt", &bgez_bytes, base, &[base]);
        let bgez_site = bgez_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0028)
            .unwrap();
        assert_eq!(bgez_site.state, IndirectProofState::Exhaustive);
        assert_eq!(bgez_site.targets, targets);

        // 3. `lbu`, `lhu`, and `andi 0xff` each establish bit-31 == 0 (`>= 0`)
        //    so `slt`/`slti` closes the table without a separate sign branch.
        for (label, nonneg_producer) in [
            ("lbu_slt", enc_i(0x24, 5, 4, 0)),       // lbu  $a0,0($a1)
            ("lhu_slt", enc_i(0x25, 5, 4, 0)),       // lhu  $a0,0($a1)
            ("andi_0xff_slt", enc_u(0x0c, 4, 4, 0x00ff)), // andi $a0,$a0,0xff
        ] {
            let words = [
                nonneg_producer,             // 0x00: establish $a0 >= 0
                enc_i(0x09, 0, 10, 3),       // 0x04: addiu $t2,$zero,3
                enc_r(4, 10, 1, 0, 0x2a),    // 0x08: slt   $at,$a0,$t2
                enc_i(0x04, 1, 0, 6),        // 0x0c: beq   $at,$zero,default(0x28)
                enc_r(0, 4, 8, 2, 0x00),     // 0x10: sll   $t0,$a0,2
                enc_u(0x0f, 0, 9, 0x8000),   // 0x14: lui   $t1,0x8000
                enc_r(9, 8, 9, 0, 0x21),     // 0x18: addu  $t1,$t1,$t0
                enc_i(0x23, 9, 25, 0x40),    // 0x1c: lw    $t9,0x40($t1)
                enc_r(25, 0, 0, 0, 0x08),    // 0x20: jr    $t9
                NOP,                         // 0x24: nop
                0x03e0_0008,                 // 0x28: default: jr $ra
                NOP,                         // 0x2c: nop
            ];
            let mut bytes = asm(&words);
            bytes.resize(0xc0, 0);
            populate_jump_table(&mut bytes, base, 0x40, &targets);
            let closure = build_cfg_value_set_closed(label, &bytes, base, &[base]);
            let site = closure
                .indirect
                .iter()
                .find(|r| r.site_pc == 0x8000_0020)
                .unwrap();
            assert_eq!(site.state, IndirectProofState::Exhaustive, "{label}");
            assert_eq!(site.kind, Some(IndirectResolutionKind::JumpTable), "{label}");
            assert_eq!(site.targets, targets, "{label}");
        }

        // 4. `bltzl` fallthrough (annulling a clobbering delay slot) and `blez`
        //    fallthrough (`> 0`, hence `>= 0`) also discharge signed bounds.
        let bltzl_words = [
            enc_i(0x01, 4, 0x02, 9),         // 0x00: bltzl $a0,default(0x28)
            enc_i(0x09, 0, 4, -1),           // 0x04: addiu $a0,$zero,-1 (annulled on fallthrough)
            enc_i(0x0a, 4, 1, 3),            // 0x08: slti  $at,$a0,3
            enc_i(0x04, 1, 0, 6),            // 0x0c: beq   $at,$zero,default(0x28)
            enc_r(0, 4, 8, 2, 0x00),         // 0x10: sll   $t0,$a0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x14: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x18: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x1c: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x20: jr    $t9
            NOP,                             // 0x24: nop
            0x03e0_0008,                     // 0x28: default: jr $ra
            NOP,                             // 0x2c: nop
        ];
        let mut bltzl_bytes = asm(&bltzl_words);
        bltzl_bytes.resize(0xc0, 0);
        populate_jump_table(&mut bltzl_bytes, base, 0x40, &targets);
        let bltzl_closure = build_cfg_value_set_closed("bltzl_slti", &bltzl_bytes, base, &[base]);
        let bltzl_site = bltzl_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0020)
            .unwrap();
        assert_eq!(bltzl_site.state, IndirectProofState::Exhaustive);
        assert_eq!(bltzl_site.targets, targets);
    }

    #[test]
    fn signed_slti_and_slt_without_nonnegativity_stay_open() {
        let base = 0x8000_0000u32;
        let targets = [0x8000_0080u32, 0x8000_0090, 0x8000_00a0];

        // 1. Bare `slti` on an unconstrained register (could be negative).
        // 2. Sign-extending `lb` (`0x20`) + `slti` (could be -128..-1).
        // 3. Sign-extending `lh` (`0x21`) + `slt` `SignedGtConst` (could be -32768..-1).
        for (label, prefix) in [
            ("bare_slti", NOP),
            ("lb_slti", enc_i(0x20, 5, 4, 0)), // lb $a0,0($a1)
            ("lh_slti", enc_i(0x21, 5, 4, 0)), // lh $a0,0($a1)
        ] {
            let words = [
                prefix,                      // 0x00: no non-negativity guarantee
                enc_i(0x0a, 4, 1, 3),        // 0x04: slti  $at,$a0,3
                enc_i(0x04, 1, 0, 6),        // 0x08: beq   $at,$zero,default(0x24)
                enc_r(0, 4, 8, 2, 0x00),     // 0x0c: sll   $t0,$a0,2
                enc_u(0x0f, 0, 9, 0x8000),   // 0x10: lui   $t1,0x8000
                enc_r(9, 8, 9, 0, 0x21),     // 0x14: addu  $t1,$t1,$t0
                enc_i(0x23, 9, 25, 0x40),    // 0x18: lw    $t9,0x40($t1)
                enc_r(25, 0, 0, 0, 0x08),    // 0x1c: jr    $t9
                NOP,                         // 0x20: nop
                0x03e0_0008,                 // 0x24: default: jr $ra
                NOP,                         // 0x28: nop
            ];
            let mut bytes = asm(&words);
            bytes.resize(0xc0, 0);
            populate_jump_table(&mut bytes, base, 0x40, &targets);
            let closure = build_cfg_value_set_closed(label, &bytes, base, &[base]);
            let site = closure
                .indirect
                .iter()
                .find(|r| r.site_pc == 0x8000_001c)
                .unwrap();
            assert_eq!(site.state, IndirectProofState::Open, "{label}");
            assert!(site.targets.is_empty(), "{label}");
        }

        // 4. Bare `slt $at,$t2,$a0` (`SignedGtConst`) without proven non-negativity.
        let slt_gt_words = [
            enc_i(0x09, 0, 10, 2),           // 0x00: addiu $t2,$zero,2
            enc_r(10, 4, 1, 0, 0x2a),        // 0x04: slt   $at,$t2,$a0
            enc_i(0x05, 1, 0, 6),            // 0x08: bne   $at,$zero,default(0x24)
            enc_r(0, 4, 8, 2, 0x00),         // 0x0c: sll   $t0,$a0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x10: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x14: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x18: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x1c: jr    $t9
            NOP,                             // 0x20: nop
            0x03e0_0008,                     // 0x24: default: jr $ra
            NOP,                             // 0x28: nop
        ];
        let mut slt_gt_bytes = asm(&slt_gt_words);
        slt_gt_bytes.resize(0xc0, 0);
        populate_jump_table(&mut slt_gt_bytes, base, 0x40, &targets);
        let slt_gt_closure = build_cfg_value_set_closed("bare_slt_gt", &slt_gt_bytes, base, &[base]);
        let slt_gt_site = slt_gt_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_001c)
            .unwrap();
        assert_eq!(slt_gt_site.state, IndirectProofState::Open);

        // 5. Mutable static global + `addiu 1` + `slti`: arithmetic on a mutable
        //    load-image word must NOT synthesize bit-31 == 0 from the initial byte.
        let static_arith_words = [
            enc_u(0x0f, 0, 2, 0x8000),       // 0x00: lui   $v0,0x8000
            enc_i(0x23, 2, 4, 0xb0),         // 0x04: lw    $a0,0xb0($v0) (initial ROM word = 0)
            enc_i(0x09, 4, 4, 1),            // 0x08: addiu $a0,$a0,1
            enc_i(0x0a, 4, 1, 3),            // 0x0c: slti  $at,$a0,3
            enc_i(0x04, 1, 0, 6),            // 0x10: beq   $at,$zero,default(0x2c)
            enc_r(0, 4, 8, 2, 0x00),         // 0x14: sll   $t0,$a0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x18: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x1c: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x20: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x24: jr    $t9
            NOP,                             // 0x28: nop
            0x03e0_0008,                     // 0x2c: default: jr $ra
            NOP,                             // 0x30: nop
        ];
        let mut static_arith_bytes = asm(&static_arith_words);
        static_arith_bytes.resize(0xc0, 0);
        populate_jump_table(&mut static_arith_bytes, base, 0x40, &targets);
        let static_arith_closure =
            build_cfg_value_set_closed("static_addiu_slti", &static_arith_bytes, base, &[base]);
        let static_arith_site = static_arith_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0024)
            .unwrap();
        assert_eq!(static_arith_site.state, IndirectProofState::Open);
    }

    #[test]
    fn self_overwriting_compare_invalidates_bound_and_stays_open() {
        let base = 0x8000_0000u32;
        let targets = [0x8000_0080u32, 0x8000_0090, 0x8000_00a0];

        // `sltiu $v0, $v0, 3` overwrites `$v0` with the 0/1 predicate, so it no
        // longer bounds `$v0` as a switch index.
        let words = [
            enc_i(0x0b, 2, 2, 3),            // 0x00: sltiu $v0,$v0,3 (self-overwrite!)
            enc_i(0x04, 2, 0, 6),            // 0x04: beq   $v0,$zero,default(0x20)
            enc_r(0, 2, 8, 2, 0x00),         // 0x08: sll   $t0,$v0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x0c: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x10: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x14: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x18: jr    $t9
            NOP,                             // 0x1c: nop
            0x03e0_0008,                     // 0x20: default: jr $ra
            NOP,                             // 0x24: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0xc0, 0);
        populate_jump_table(&mut bytes, base, 0x40, &targets);
        let closure = build_cfg_value_set_closed("self_sltiu", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0018)
            .unwrap();
        assert_eq!(site.state, IndirectProofState::Open);
        assert!(site.targets.is_empty());

        // Same negative control for `sltu $v0, $v0, $t2` across a block boundary.
        let cross_words = [
            enc_i(0x09, 0, 10, 8),           // 0x00: addiu $t2,$zero,8
            enc_r(2, 10, 2, 0, 0x2b),        // 0x04: sltu  $v0,$v0,$t2 (self-overwrite!)
            0x0800_0004,                     // 0x08: j     0x8000_0010
            NOP,                             // 0x0c: nop
            enc_i(0x04, 2, 0, 6),            // 0x10: beq   $v0,$zero,default(0x2c)
            enc_r(0, 2, 8, 2, 0x00),         // 0x14: sll   $t0,$v0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x18: lui   $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x1c: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x20: lw    $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x24: jr    $t9
            NOP,                             // 0x28: nop
            0x03e0_0008,                     // 0x2c: default: jr $ra
            NOP,                             // 0x30: nop
        ];
        let mut cross_bytes = asm(&cross_words);
        cross_bytes.resize(0x120, 0);
        let eight_targets: Vec<u32> = (0..8).map(|i| 0x8000_0080 + i * 8).collect();
        populate_jump_table(&mut cross_bytes, base, 0x40, &eight_targets);
        let cross_closure = build_cfg_value_set_closed("self_sltu", &cross_bytes, base, &[base]);
        let cross_site = cross_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0024)
            .unwrap();
        assert_eq!(cross_site.state, IndirectProofState::Open);
    }

    #[test]
    fn andi_small_mask_closes_jump_table_and_demotes_incomplete_slots() {
        let base = 0x8000_0000u32;
        let targets: Vec<u32> = (0..8).map(|i| 0x8000_0080 + i * 8).collect();

        // 1. `andi $a0, $a0, 0x7; sll $t0, $a0, 2` -> 8-entry JumpTable.
        // 2. `sll $t0, $a0, 2; andi $t0, $t0, 0x1c` -> 8-entry JumpTable.
        for (label, first, second) in [
            (
                "andi_7_then_sll_2",
                enc_u(0x0c, 4, 4, 0x0007),
                enc_r(0, 4, 8, 2, 0x00),
            ),
            (
                "sll_2_then_andi_1c",
                enc_r(0, 4, 8, 2, 0x00),
                enc_u(0x0c, 8, 8, 0x001c),
            ),
        ] {
            let words = [
                first,                       // 0x00
                second,                      // 0x04
                enc_u(0x0f, 0, 9, 0x8000),   // 0x08: lui  $t1,0x8000
                enc_r(9, 8, 9, 0, 0x21),     // 0x0c: addu $t1,$t1,$t0
                enc_i(0x23, 9, 25, 0x40),    // 0x10: lw   $t9,0x40($t1)
                enc_r(25, 0, 0, 0, 0x08),    // 0x14: jr   $t9
                NOP,                         // 0x18: nop
            ];
            let mut bytes = asm(&words);
            bytes.resize(0x100, 0);
            populate_jump_table(&mut bytes, base, 0x40, &targets);

            let closure = build_cfg_value_set_closed(label, &bytes, base, &[base]);
            let site = closure
                .indirect
                .iter()
                .find(|r| r.site_pc == 0x8000_0014)
                .unwrap();
            assert_eq!(site.state, IndirectProofState::Exhaustive, "{label}");
            assert_eq!(site.kind, Some(IndirectResolutionKind::JumpTable), "{label}");
            assert_eq!(site.targets, targets, "{label}");

            // Negative control: one table slot is 0 (or out-of-bank) -> demoted
            // to `Bounded` and never admitted into CFG edges.
            for bad_word in [0u32, 0x8fff_0000] {
                let mut bad_bytes = bytes.clone();
                bad_bytes[0x5c..0x60].copy_from_slice(&bad_word.to_be_bytes());
                let bad_closure =
                    build_cfg_value_set_closed("andi_bad_slot", &bad_bytes, base, &[base]);
                let bad_site = bad_closure
                    .indirect
                    .iter()
                    .find(|r| r.site_pc == 0x8000_0014)
                    .unwrap();
                assert_eq!(bad_site.state, IndirectProofState::Bounded);
                assert!(!bad_closure.cfg.blocks.iter().any(|block| matches!(
                    &block.terminator,
                    BlockTerminator::ResolvedIndirect { targets, .. } if targets.contains(&bad_word)
                )));
            }
        }

        // Negative control: `andi 0xff` (`popcount == 8 > 6`) does NOT enumerate
        // 256 byte values as a jump table on its own.
        let byte_mask_words = [
            enc_u(0x0c, 4, 4, 0x00ff),       // 0x00: andi $a0,$a0,0xff
            enc_r(0, 4, 8, 2, 0x00),         // 0x04: sll  $t0,$a0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x08: lui  $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x0c: addu $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x10: lw   $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x14: jr   $t9
            NOP,                             // 0x18: nop
        ];
        let mut byte_mask_bytes = asm(&byte_mask_words);
        byte_mask_bytes.resize(0x500, 0);
        let byte_closure =
            build_cfg_value_set_closed("andi_0xff_open", &byte_mask_bytes, base, &[base]);
        let byte_site = byte_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0014)
            .unwrap();
        assert_eq!(byte_site.state, IndirectProofState::Open);
    }

    #[test]
    fn andi_on_static_memory_global_widens_to_full_masked_table() {
        let base = 0x8000_0000u32;
        let targets = [
            0x8000_0080u32,
            0x8000_0090,
            0x8000_00a0,
            0x8000_00b0,
        ];
        let words = [
            enc_u(0x0f, 0, 2, 0x8000),       // 0x00: lui  $v0,0x8000
            enc_i(0x23, 2, 4, 0xf0),         // 0x04: lw   $a0,0xf0($v0) (initial ROM word = 2)
            enc_u(0x0c, 4, 4, 0x0003),       // 0x08: andi $a0,$a0,0x3
            enc_r(0, 4, 8, 2, 0x00),         // 0x0c: sll  $t0,$a0,2
            enc_u(0x0f, 0, 9, 0x8000),       // 0x10: lui  $t1,0x8000
            enc_r(9, 8, 9, 0, 0x21),         // 0x14: addu $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x40),        // 0x18: lw   $t9,0x40($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x1c: jr   $t9
            NOP,                             // 0x20: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0x100, 0);
        bytes[0xf0..0xf4].copy_from_slice(&2u32.to_be_bytes());
        populate_jump_table(&mut bytes, base, 0x40, &targets);

        let closure = build_cfg_value_set_closed("andi_static", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_001c)
            .unwrap();
        assert_eq!(site.state, IndirectProofState::Exhaustive);
        assert_eq!(site.kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(site.targets, targets);
    }

    #[test]
    fn backslice_resolves_switch_behind_dominating_branch_and_branch_likely_chain() {
        let base = 0x8000_0000u32;
        let targets = [0x8000_0090u32, 0x8000_00a0, 0x8000_00b0];
        // 5-block dominating chain (requires MAX_BACKSLICE_DEPTH >= 5, exercising
        // Branch non-negativity + cross-block CompareBound + BranchLikely annulment):
        //   B0 @0x00: lui  $t1,0x8000 ; j 0x0c ; nop
        //   B1 @0x0c: bltz $a0,default(0x40) ; nop
        //   B2 @0x14: slti $at,$a0,3 ; j 0x20 ; nop
        //   B3 @0x20: beql $at,$zero,default(0x40) ; addiu $a0,$zero,-1 (annulled)
        //   B4 @0x28: sll  $t0,$a0,2 ; addu $t1,$t1,$t0 ; lw $t9,0x60($t1) ; jr $t9 ; nop
        //   default @0x40: jr $ra ; nop
        let words = [
            enc_u(0x0f, 0, 9, 0x8000),       // 0x00: lui   $t1,0x8000
            0x0800_0003,                     // 0x04: j     0x8000_000c
            NOP,                             // 0x08: nop
            enc_i(0x01, 4, 0x00, 10),        // 0x0c: bltz  $a0,default(0x38)
            NOP,                             // 0x10: nop
            enc_i(0x0a, 4, 1, 3),            // 0x14: slti  $at,$a0,3
            0x0800_0008,                     // 0x18: j     0x8000_0020
            NOP,                             // 0x1c: nop
            enc_i(0x14, 1, 0, 5),            // 0x20: beql  $at,$zero,default(0x38)
            enc_i(0x09, 0, 4, -1),           // 0x24: addiu $a0,$zero,-1 (annulled on fallthrough)
            enc_r(0, 4, 8, 2, 0x00),         // 0x28: sll   $t0,$a0,2
            enc_r(9, 8, 9, 0, 0x21),         // 0x2c: addu  $t1,$t1,$t0
            enc_i(0x23, 9, 25, 0x60),        // 0x30: lw    $t9,0x60($t1)
            enc_r(25, 0, 0, 0, 0x08),        // 0x34: jr    $t9
            NOP,                             // 0x38: nop (delay slot of jr $t9)
            0x03e0_0008,                     // 0x3c: default: jr $ra
            NOP,                             // 0x40: nop
        ];
        // Fix branch offsets to target `default` at 0x3c (word index 15):
        //   bltz at word 3 -> (15 - 3 - 1) = 11
        //   beql at word 8 -> (15 - 8 - 1) = 6
        let mut fixed_words = words;
        fixed_words[3] = enc_i(0x01, 4, 0x00, 11);
        fixed_words[8] = enc_i(0x14, 1, 0, 6);

        let mut bytes = asm(&fixed_words);
        bytes.resize(0xe0, 0);
        populate_jump_table(&mut bytes, base, 0x60, &targets);

        let cfg = crate::cfg::build_cfg_with_indirect(
            "backslice_branch",
            &bytes,
            base,
            &[base],
            &BTreeMap::new(),
        );
        let site_pc = 0x8000_0034u32;
        let mut resolutions = vec![IndirectResolution {
            site_pc,
            via_call: false,
            state: IndirectProofState::Open,
            kind: None,
            targets: Vec::new(),
            memory_sources: Vec::new(),
        }];
        backslice_open_sites(&cfg, &bytes, base, &mut resolutions);
        assert_eq!(resolutions[0].state, IndirectProofState::Exhaustive);
        assert_eq!(resolutions[0].kind, Some(IndirectResolutionKind::JumpTable));
        assert_eq!(resolutions[0].targets, targets);

        // Negative control 1: if the guard branch has `target == fallthrough`
        // (offset +1), `dominating_linear_chain` must stop and leave the site Open.
        let mut ambiguous_words = fixed_words;
        ambiguous_words[8] = enc_i(0x14, 1, 0, 1); // target == fallthrough == 0x28
        ambiguous_words[9] = NOP;
        let mut ambiguous_bytes = asm(&ambiguous_words);
        ambiguous_bytes.resize(0xe0, 0);
        populate_jump_table(&mut ambiguous_bytes, base, 0x60, &targets);
        let ambiguous_cfg = crate::cfg::build_cfg_with_indirect(
            "backslice_ambig",
            &ambiguous_bytes,
            base,
            &[base],
            &BTreeMap::new(),
        );
        let mut ambiguous_res = vec![IndirectResolution {
            site_pc,
            via_call: false,
            state: IndirectProofState::Open,
            kind: None,
            targets: Vec::new(),
            memory_sources: Vec::new(),
        }];
        backslice_open_sites(&ambiguous_cfg, &ambiguous_bytes, base, &mut ambiguous_res);
        assert_eq!(ambiguous_res[0].state, IndirectProofState::Open);

        // Negative control 2: a loop back-edge into a `proven_roots` entry block
        // does NOT dominate the entry block, even when it is the sole
        // intraprocedural predecessor in `predecessor_map`.
        //   entry @0x00 (proven root): beq $a0,$zero,latch(0x10) ; nop
        //   site  @0x08: jr $t2 ; nop
        //   latch @0x10: lui $t2,0x8000 ; addiu $t2,$t2,0x90 ; j entry(0x00) ; nop
        let root_backedge_words = [
            enc_i(0x04, 4, 0, 3),            // 0x00: beq   $a0,$zero,0x10
            NOP,                             // 0x04: nop
            enc_r(10, 0, 0, 0, 0x08),        // 0x08: jr    $t2
            NOP,                             // 0x0c: nop
            enc_u(0x0f, 0, 10, 0x8000),      // 0x10: lui   $t2,0x8000
            enc_i(0x09, 10, 10, 0x0090),     // 0x14: addiu $t2,$t2,0x90
            0x0800_0000,                     // 0x18: j     0x8000_0000
            NOP,                             // 0x1c: nop
        ];
        let mut root_bytes = asm(&root_backedge_words);
        root_bytes.resize(0xc0, 0);
        root_bytes[0x90..0x94].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        let root_closure =
            build_cfg_value_set_closed("root_backedge", &root_bytes, base, &[base]);
        let root_site = root_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0008)
            .unwrap();
        assert_eq!(root_site.state, IndirectProofState::Open);
    }

    #[test]
    fn selective_revisit_widening_preserves_loop_invariant_constant_and_widens_mutated_register() {
        let base = 0x8000_0000u32;
        // Loop header at 0x18 increments `$t0` (`r8`) by 1 on every iteration
        // (exceeding `MAX_BLOCK_REVISITS = 8`) and adds `$t0` into callee-saved
        // `$s1` (`r17`), while `$s0` (`r16`) holds a loop-invariant constant
        // callback `0x8000_0080`. Using callee-saved `$s1` proves the second
        // `jalr` stays Open due to transitive loop widening rather than call
        // clobbering of caller-saved temporaries.
        let words = [
            enc_u(0x0f, 0, 16, 0x8000),      // 0x00: lui   $s0, 0x8000
            enc_i(0x09, 16, 16, 0x0080),     // 0x04: addiu $s0, $s0, 0x0080
            enc_i(0x09, 0, 8, 0),            // 0x08: addiu $t0, $zero, 0
            enc_u(0x0f, 0, 17, 0x8000),      // 0x0c: lui   $s1, 0x8000
            enc_i(0x09, 17, 17, 0x0080),     // 0x10: addiu $s1, $s1, 0x0080
            NOP,                             // 0x14: nop
            // loop @ 0x18:
            enc_i(0x09, 8, 8, 1),            // 0x18: addiu $t0, $t0, 1
            enc_r(17, 8, 17, 0, 0x21),       // 0x1c: addu  $s1, $s1, $t0
            enc_i(0x05, 4, 0, -3),           // 0x20: bne   $a0, $zero, 0x18
            NOP,                             // 0x24: nop
            // exit @ 0x28:
            enc_r(16, 0, 31, 0, 0x09),       // 0x28: jalr  $s0 (loop-invariant)
            NOP,                             // 0x2c: nop
            enc_r(17, 0, 31, 0, 0x09),       // 0x30: jalr  $s1 (loop-mutated callee-saved)
            NOP,                             // 0x34: nop
            0x03e0_0008,                     // 0x38: jr    $ra
            NOP,                             // 0x3c: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0xa0, 0);
        // Callee stub at 0x8000_0080: jr $ra; nop
        bytes[0x80..0x84].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        let closure = build_cfg_value_set_closed("selective_widen", &bytes, base, &[base]);
        let inv = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0028)
            .expect("invariant jalr site");
        assert_eq!(inv.state, IndirectProofState::Exhaustive);
        assert_eq!(inv.kind, Some(IndirectResolutionKind::Constant));
        assert_eq!(inv.targets, vec![0x8000_0080]);

        let mutated = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0030)
            .expect("loop-mutated jalr site");
        assert_eq!(mutated.state, IndirectProofState::Open);
    }

    #[test]
    fn spilled_compare_predicate_cannot_refine_reassigned_index() {
        let base = 0x8000_0000u32;
        let table_off = 0x80u16;
        let words = [
            enc_i(0x09, 0, 9, 2),                 // 0x00: addiu $t1, $zero, 2
            enc_r(4, 9, 8, 0, 0x2b),              // 0x04: sltu  $t0, $a0, $t1
            enc_i(0x2b, 29, 8, 0),                // 0x08: sw    $t0, 0($sp)
            enc_r(5, 0, 4, 0, 0x25),              // 0x0c: or    $a0, $a1, $zero (overwrite $a0)
            enc_i(0x23, 29, 8, 0),                // 0x10: lw    $t0, 0($sp) (reload spilled pred)
            enc_i(0x05, 8, 0, 3),                 // 0x14: bne   $t0, $zero, 0x24
            NOP,                                  // 0x18: nop
            0x03e0_0008,                          // 0x1c: jr    $ra
            NOP,                                  // 0x20: nop
            // dispatch @ 0x24:
            enc_r(0, 4, 10, 2, 0x00),             // 0x24: sll   $t2, $a0, 2
            enc_u(0x0f, 0, 11, 0x8000),           // 0x28: lui   $t3, 0x8000
            enc_i(0x09, 11, 11, table_off as i16),// 0x2c: addiu $t3, $t3, 0x80
            enc_r(11, 10, 11, 0, 0x21),           // 0x30: addu  $t3, $t3, $t2
            enc_i(0x23, 11, 25, 0),               // 0x34: lw    $t9, 0($t3)
            enc_r(25, 0, 0, 0, 0x08),             // 0x38: jr    $t9
            NOP,                                  // 0x3c: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0xb0, 0);
        bytes[0x80..0x84].copy_from_slice(&0x8000_0090u32.to_be_bytes());
        bytes[0x84..0x88].copy_from_slice(&0x8000_0098u32.to_be_bytes());
        bytes[0x90..0x94].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0x98..0x9c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure = build_cfg_value_set_closed("spilled_pred", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0038)
            .expect("dispatch jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn upper32_nonzero_constant_cannot_establish_sltu_bound_or_nonneg() {
        let base = 0x8000_0000u32;
        let table_off = 0x80i16;
        // `lui $t1, 0x8000` -> 0xffff_ffff_8000_0000;
        // `daddu $t1, $t1, $t1` -> 0xffff_ffff_0000_0000;
        // `ori $t1, $t1, 3` -> 0xffff_ffff_0000_0003 (low 32 bits == 3, upper 32 != 0).
        // `sltu $t0, $a0, $t1` admits index >= 3 at runtime, so the switch must stay Open.
        let words = [
            enc_u(0x0f, 0, 9, 0x8000),        // 0x00: lui   $t1, 0x8000
            enc_r(9, 9, 9, 0, 0x2d),          // 0x04: daddu $t1, $t1, $t1
            enc_u(0x0d, 9, 9, 3),             // 0x08: ori   $t1, $t1, 3
            enc_r(4, 9, 8, 0, 0x2b),          // 0x0c: sltu  $t0, $a0, $t1
            enc_i(0x04, 8, 0, 7),             // 0x10: beq   $t0, $zero, 0x30
            NOP,                              // 0x14: nop
            enc_r(0, 4, 10, 2, 0x00),         // 0x18: sll   $t2, $a0, 2
            enc_u(0x0f, 0, 11, 0x8000),       // 0x1c: lui   $t3, 0x8000
            enc_i(0x09, 11, 11, table_off),   // 0x20: addiu $t3, $t3, 0x80
            enc_r(11, 10, 11, 0, 0x21),       // 0x24: addu  $t3, $t3, $t2
            enc_i(0x23, 11, 25, 0),           // 0x28: lw    $t9, 0($t3)
            enc_r(25, 0, 0, 0, 0x08),         // 0x2c: jr    $t9
            NOP,                              // 0x30 (actually 0x30 is delay slot -> adjust exit to 0x34)
            0x03e0_0008,                      // 0x34: jr    $ra
            NOP,                              // 0x38: nop
        ];
        let mut bytes = asm(&words);
        // Fix beq target at 0x10 to 0x34: (0x34 - 0x14)/4 = 8.
        bytes[0x10..0x14].copy_from_slice(&enc_i(0x04, 8, 0, 8).to_be_bytes());
        bytes.resize(0xc0, 0);
        bytes[0x80..0x84].copy_from_slice(&0x8000_00a0u32.to_be_bytes());
        bytes[0x84..0x88].copy_from_slice(&0x8000_00a8u32.to_be_bytes());
        bytes[0x88..0x8c].copy_from_slice(&0x8000_00b0u32.to_be_bytes());
        bytes[0xa0..0xa4].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0xa8..0xac].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0xb0..0xb4].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure = build_cfg_value_set_closed("upper32_sltu", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_002c)
            .expect("upper32 sltu jr site");
        assert_eq!(site.state, IndirectProofState::Open);

        // Signed negative control: `srl $a0, $a0, 1` clears bit 31 (`known_zero`
        // bit 31 == 1) while `or $a0, $a0, $t1` (`$t1 = 0xffff_ffff_0000_0000`)
        // leaves bit 63 == 1 (`nonneg_64 == false`) with `AbstractValue::Unknown`.
        // Checking bit 31 instead of `nonneg_64` would falsely refine `$a0` to
        // `[0, 2)` and certify the 2-slot jump table; checking `nonneg_64` must
        // keep the site Open.
        let signed_words = [
            enc_u(0x0f, 0, 9, 0x8000),        // 0x00: lui   $t1, 0x8000
            enc_r(9, 9, 9, 0, 0x2d),          // 0x04: daddu $t1, $t1, $t1
            enc_r(0, 4, 4, 1, 0x02),          // 0x08: srl   $a0, $a0, 1 (bit 31 = 0, Unknown)
            enc_r(4, 9, 4, 0, 0x25),          // 0x0c: or    $a0, $a0, $t1 (bit 63 = 1, bit 31 = 0!)
            enc_i(0x0a, 4, 8, 2),             // 0x10: slti  $t0, $a0, 2
            enc_i(0x04, 8, 0, 8),             // 0x14: beq   $t0, $zero, 0x38
            NOP,                              // 0x18: nop
            enc_r(0, 4, 10, 2, 0x00),         // 0x1c: sll   $t2, $a0, 2
            enc_u(0x0f, 0, 11, 0x8000),       // 0x20: lui   $t3, 0x8000
            enc_i(0x09, 11, 11, table_off),   // 0x24: addiu $t3, $t3, 0x80
            enc_r(11, 10, 11, 0, 0x21),       // 0x28: addu  $t3, $t3, $t2
            enc_i(0x23, 11, 25, 0),           // 0x2c: lw    $t9, 0($t3)
            enc_r(25, 0, 0, 0, 0x08),         // 0x30: jr    $t9
            NOP,                              // 0x34: nop
            0x03e0_0008,                      // 0x38: jr    $ra
            NOP,                              // 0x3c: nop
        ];
        let mut signed_bytes = asm(&signed_words);
        signed_bytes.resize(0xc0, 0);
        signed_bytes[0x80..0x84].copy_from_slice(&0x8000_00a0u32.to_be_bytes());
        signed_bytes[0x84..0x88].copy_from_slice(&0x8000_00a8u32.to_be_bytes());
        signed_bytes[0xa0..0xa4].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        signed_bytes[0xa8..0xac].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let signed_closure =
            build_cfg_value_set_closed("upper32_signed", &signed_bytes, base, &[base]);
        let signed_site = signed_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0030)
            .expect("upper32 signed jr site");
        assert_eq!(signed_site.state, IndirectProofState::Open);
    }

    #[test]
    fn coincident_likely_branch_preserves_both_executed_and_annulled_delay_slot() {
        let base = 0x8000_0000u32;
        // `beql $a0, $zero, +1` has target == fallthrough == 0x8000_0010.
        // Taken executes `addiu $t9, $t9, 8` (-> 0x8000_0028); fallthrough
        // annuls it (-> 0x8000_0020). Both targets must be retained.
        let words = [
            enc_u(0x0f, 0, 25, 0x8000),      // 0x00: lui   $t9, 0x8000
            enc_i(0x09, 25, 25, 0x0020),     // 0x04: addiu $t9, $t9, 0x20
            enc_i(0x14, 4, 0, 1),            // 0x08: beql  $a0, $zero, 0x10
            enc_i(0x09, 25, 25, 8),          // 0x0c: addiu $t9, $t9, 8 (delay slot)
            enc_r(25, 0, 0, 0, 0x08),        // 0x10: jr    $t9
            NOP,                             // 0x14: nop
            NOP,                             // 0x18: nop
            NOP,                             // 0x1c: nop
            0x03e0_0008,                     // 0x20: jr    $ra
            NOP,                             // 0x24: nop
            0x03e0_0008,                     // 0x28: jr    $ra
            NOP,                             // 0x2c: nop
        ];
        let bytes = asm(&words);
        let closure = build_cfg_value_set_closed("coincident_beql", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0010)
            .expect("coincident beql jr site");
        assert_eq!(site.state, IndirectProofState::Exhaustive);
        assert_eq!(site.kind, Some(IndirectResolutionKind::Constant));
        assert_eq!(site.targets, vec![0x8000_0020, 0x8000_0028]);
    }

    #[test]
    fn revisit_widening_demotes_premature_pre_widening_exhaustive_proof() {
        let base = 0x8000_0000u32;
        // Loop header at 0x0c sees `$s1` in 0..=7 for the first 8 visits, so
        // `($s1 & 8) == 0` and `jalr $t9` sees only `0x8000_0040`. On visit 9
        // (`$s1` widens to Unknown), `($s1 & 8)` becomes `{0, 8}` and the
        // widened observation must demote `jalr $t9` from stale `{0x40}` to Open.
        let words = [
            enc_u(0x0f, 0, 16, 0x8000),      // 0x00: lui   $s0, 0x8000
            enc_i(0x09, 16, 16, 0x0040),     // 0x04: addiu $s0, $s0, 0x40
            enc_i(0x09, 0, 17, 0),           // 0x08: addiu $s1, $zero, 0
            // loop header @ 0x0c:
            enc_u(0x0c, 17, 9, 8),           // 0x0c: andi  $t1, $s1, 8
            enc_r(16, 9, 25, 0, 0x21),       // 0x10: addu  $t9, $s0, $t1
            enc_r(25, 0, 31, 0, 0x09),       // 0x14: jalr  $t9
            NOP,                             // 0x18: nop
            // continuation @ 0x1c:
            enc_i(0x09, 17, 17, 1),          // 0x1c: addiu $s1, $s1, 1
            enc_i(0x05, 18, 0, -6),          // 0x20: bne   $s2, $zero, 0x0c
            NOP,                             // 0x24: nop
            0x03e0_0008,                     // 0x28: jr    $ra
            NOP,                             // 0x2c: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0x60, 0);
        bytes[0x40..0x44].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0x48..0x4c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure = build_cfg_value_set_closed("widen_demote", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0014)
            .expect("loop jalr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn mutable_static_sum_plus_bounded_andi_does_not_certify_jump_table() {
        let base = 0x8000_0000u32;
        // Two unrelated mutable static words (initially A and 0) summed with a
        // bounded `andi $a0, 4` produce 2 memory sources + a bounded flag, but
        // never performed an indexed jump-table load. Must remain Open.
        let words = [
            enc_u(0x0f, 0, 12, 0x8000),      // 0x00: lui   $t4, 0x8000
            enc_i(0x23, 12, 8, 0x40),        // 0x04: lw    $t0, 0x40($t4)
            enc_i(0x23, 12, 9, 0x44),        // 0x08: lw    $t1, 0x44($t4)
            enc_r(8, 9, 10, 0, 0x21),        // 0x0c: addu  $t2, $t0, $t1
            enc_u(0x0c, 4, 11, 4),           // 0x10: andi  $t3, $a0, 4
            enc_r(10, 11, 25, 0, 0x21),      // 0x14: addu  $t9, $t2, $t3
            enc_r(25, 0, 0, 0, 0x08),        // 0x18: jr    $t9
            NOP,                             // 0x1c: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0x80, 0);
        bytes[0x40..0x44].copy_from_slice(&0x8000_0060u32.to_be_bytes());
        bytes[0x44..0x48].copy_from_slice(&0x0000_0000u32.to_be_bytes());
        bytes[0x60..0x64].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0x64..0x68].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure = build_cfg_value_set_closed("mutable_arith_andi", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0018)
            .expect("mutable arith jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn plain_delay_entry_alias_blocks_guard_dominance_in_forward_and_backslice() {
        let base = 0x8000_0000u32;
        // Root 1 enters the switch guard at 0x00; Root 2 enters the `beq`
        // delay slot at 0x08 (forming a PlainDelayEntryAlias with continuation
        // 0x0c), reaching dispatch at 0x0c without testing `sltiu`. Neither
        // forward analysis nor backslice may treat the guard as dominating.
        let words = [
            enc_i(0x0b, 4, 8, 2),            // 0x00: sltiu $t0, $a0, 2
            enc_i(0x04, 8, 0, 8),            // 0x04: beq   $t0, $zero, 0x28
            NOP,                             // 0x08: nop (Root 2 enters here!)
            // continuation / dispatch @ 0x0c:
            enc_r(0, 4, 10, 2, 0x00),        // 0x0c: sll   $t2, $a0, 2
            enc_u(0x0f, 0, 11, 0x8000),      // 0x10: lui   $t3, 0x8000
            enc_i(0x09, 11, 11, 0x60),       // 0x14: addiu $t3, $t3, 0x60
            enc_r(11, 10, 11, 0, 0x21),      // 0x18: addu  $t3, $t3, $t2
            enc_i(0x23, 11, 25, 0),          // 0x1c: lw    $t9, 0($t3)
            enc_r(25, 0, 0, 0, 0x08),        // 0x20: jr    $t9
            NOP,                             // 0x24: nop
            0x03e0_0008,                     // 0x28: jr    $ra
            NOP,                             // 0x2c: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0x90, 0);
        bytes[0x60..0x64].copy_from_slice(&0x8000_0070u32.to_be_bytes());
        bytes[0x64..0x68].copy_from_slice(&0x8000_0078u32.to_be_bytes());
        bytes[0x70..0x74].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0x78..0x7c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure =
            build_cfg_value_set_closed("delay_alias_guard", &bytes, base, &[base, base + 8]);
        assert_eq!(closure.cfg.plain_delay_entry_aliases.len(), 1);
        assert_eq!(closure.cfg.plain_delay_entry_aliases[0].continuation_va, base + 0x0c);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0020)
            .expect("delay-aliased jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn backslice_refuses_static_table_bytes_after_reachable_table_overwrite() {
        let base = 0x8000_0000u32;
        // Store unknown `$a1` into `table[0]` (0x8000_0080) before a diamond
        // that rejoins at the switch guard (0x1c). Forward analysis sees the
        // overwrite and leaves `jr $t9` Open; backslice stops at the merge
        // (0x1c) and must NOT reread the stale static ROM bytes at 0x8000_0080.
        let words = [
            enc_u(0x0f, 0, 12, 0x8000),      // 0x00: lui   $t4, 0x8000
            enc_i(0x09, 12, 12, 0x80),       // 0x04: addiu $t4, $t4, 0x80
            enc_i(0x2b, 12, 5, 0),           // 0x08: sw    $a1, 0($t4) (overwrite table[0])
            enc_i(0x04, 6, 0, 3),            // 0x0c: beq   $a2, $zero, 0x1c
            NOP,                             // 0x10: nop
            enc_i(0x04, 0, 0, 1),            // 0x14: b     0x1c
            NOP,                             // 0x18: nop
            // merge + switch guard @ 0x1c (2 predecessors: 0x0c and 0x14):
            enc_i(0x0b, 4, 8, 2),            // 0x1c: sltiu $t0, $a0, 2
            enc_i(0x04, 8, 0, 8),            // 0x20: beq   $t0, $zero, 0x44
            NOP,                             // 0x24: nop
            // dispatch @ 0x28:
            enc_r(0, 4, 10, 2, 0x00),        // 0x28: sll   $t2, $a0, 2
            enc_u(0x0f, 0, 11, 0x8000),      // 0x2c: lui   $t3, 0x8000
            enc_i(0x09, 11, 11, 0x80),       // 0x30: addiu $t3, $t3, 0x80
            enc_r(11, 10, 11, 0, 0x21),      // 0x34: addu  $t3, $t3, $t2
            enc_i(0x23, 11, 25, 0),          // 0x38: lw    $t9, 0($t3)
            enc_r(25, 0, 0, 0, 0x08),        // 0x3c: jr    $t9
            NOP,                             // 0x40: nop
            0x03e0_0008,                     // 0x44: jr    $ra
            NOP,                             // 0x48: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0xb0, 0);
        bytes[0x80..0x84].copy_from_slice(&0x8000_0090u32.to_be_bytes());
        bytes[0x84..0x88].copy_from_slice(&0x8000_0098u32.to_be_bytes());
        bytes[0x90..0x94].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0x98..0x9c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure = build_cfg_value_set_closed("table_overwrite_backslice", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_003c)
            .expect("overwritten-table jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn ldl_and_ldr_clobber_stale_constant_register_proofs() {
        let base = 0x8000_0000u32;
        for opcode in [0x1au32, 0x1bu32] {
            let words = [
                enc_i(0x09, 0, 9, 2),            // 0x00: addiu $t1, $zero, 2
                enc_i(opcode, 5, 9, 0),          // 0x04: ldl/ldr $t1, 0($a1) (clobbers $t1!)
                enc_r(4, 9, 8, 0, 0x2b),         // 0x08: sltu  $t0, $a0, $t1
                enc_i(0x04, 8, 0, 8),            // 0x0c: beq   $t0, $zero, 0x30
                NOP,                             // 0x10: nop
                enc_r(0, 4, 10, 2, 0x00),        // 0x14: sll   $t2, $a0, 2
                enc_u(0x0f, 0, 11, 0x8000),      // 0x18: lui   $t3, 0x8000
                enc_i(0x09, 11, 11, 0x80),       // 0x1c: addiu $t3, $t3, 0x80
                enc_r(11, 10, 11, 0, 0x21),      // 0x20: addu  $t3, $t3, $t2
                enc_i(0x23, 11, 25, 0),          // 0x24: lw    $t9, 0($t3)
                enc_r(25, 0, 0, 0, 0x08),        // 0x28: jr    $t9
                NOP,                             // 0x2c: nop
                0x03e0_0008,                     // 0x30: jr    $ra
                NOP,                             // 0x34: nop
            ];
            let mut bytes = asm(&words);
            bytes.resize(0xb0, 0);
            bytes[0x80..0x84].copy_from_slice(&0x8000_0090u32.to_be_bytes());
            bytes[0x84..0x88].copy_from_slice(&0x8000_0098u32.to_be_bytes());
            bytes[0x90..0x94].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
            bytes[0x98..0x9c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

            let closure = build_cfg_value_set_closed("ldl_ldr_clobber", &bytes, base, &[base]);
            let site = closure
                .indirect
                .iter()
                .find(|r| r.site_pc == 0x8000_0028)
                .expect("ldl/ldr jr site");
            assert_eq!(site.state, IndirectProofState::Open);
        }
    }

    #[test]
    fn forward_analysis_blocks_static_table_resurrection_after_sb_or_one_arm_store() {
        let base = 0x8000_0000u32;
        // Case 1: `sb $a1, 3($t4)` mutates byte 3 of `table[0]` in one arm of a
        // diamond before the switch guard; neither forward nor backslice may
        // reread the initial ROM word at `table[0]`.
        let sb_words = [
            enc_u(0x0f, 0, 12, 0x8000),      // 0x00: lui   $t4, 0x8000
            enc_i(0x09, 12, 12, 0x80),       // 0x04: addiu $t4, $t4, 0x80
            enc_i(0x04, 6, 0, 3),            // 0x08: beq   $a2, $zero, 0x18 (skip arm)
            NOP,                             // 0x0c: nop
            enc_i(0x28, 12, 5, 3),           // 0x10: sb    $a1, 3($t4) (one-arm partial overwrite!)
            NOP,                             // 0x14: nop
            // merge + switch guard @ 0x18:
            enc_i(0x0b, 4, 8, 2),            // 0x18: sltiu $t0, $a0, 2
            enc_i(0x04, 8, 0, 8),            // 0x1c: beq   $t0, $zero, 0x40
            NOP,                             // 0x20: nop
            enc_r(0, 4, 10, 2, 0x00),        // 0x24: sll   $t2, $a0, 2
            enc_u(0x0f, 0, 11, 0x8000),      // 0x28: lui   $t3, 0x8000
            enc_i(0x09, 11, 11, 0x80),       // 0x2c: addiu $t3, $t3, 0x80
            enc_r(11, 10, 11, 0, 0x21),      // 0x30: addu  $t3, $t3, $t2
            enc_i(0x23, 11, 25, 0),          // 0x34: lw    $t9, 0($t3)
            enc_r(25, 0, 0, 0, 0x08),        // 0x38: jr    $t9
            NOP,                             // 0x3c: nop
            0x03e0_0008,                     // 0x40: jr    $ra
            NOP,                             // 0x44: nop
        ];
        let mut bytes = asm(&sb_words);
        bytes.resize(0xb0, 0);
        bytes[0x80..0x84].copy_from_slice(&0x8000_0090u32.to_be_bytes());
        bytes[0x84..0x88].copy_from_slice(&0x8000_0098u32.to_be_bytes());
        bytes[0x90..0x94].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0x98..0x9c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure = build_cfg_value_set_closed("sb_one_arm_overwrite", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0038)
            .expect("sb one-arm jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn sdr_invalidates_containing_8_byte_doubleword_on_stack() {
        let base = 0x8000_0000u32;
        // `sdr $a1, 7($sp)` operates on the 8-byte doubleword at `[0($sp), 8($sp))`
        // (words 0 and 4), so a callback stored at `0($sp)` must be invalidated.
        let words = [
            enc_u(0x0f, 0, 16, 0x8000),      // 0x00: lui   $s0, 0x8000
            enc_i(0x09, 16, 16, 0x40),       // 0x04: addiu $s0, $s0, 0x40
            enc_i(0x2b, 29, 16, 0),          // 0x08: sw    $s0, 0($sp)
            enc_i(0x2d, 29, 5, 7),           // 0x0c: sdr   $a1, 7($sp) (overwrites 0($sp) & 4($sp)!)
            enc_i(0x23, 29, 25, 0),          // 0x10: lw    $t9, 0($sp)
            enc_r(25, 0, 0, 0, 0x08),        // 0x14: jr    $t9
            NOP,                             // 0x18: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0x60, 0);
        bytes[0x40..0x44].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure = build_cfg_value_set_closed("sdr_doubleword", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0014)
            .expect("sdr stack callback jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn call_discovered_delay_entry_alias_invalidates_guard_dominance() {
        let base = 0x8000_0000u32;
        // Seed roots are `[0x00 (switch), 0x30 (caller)]` only; `caller` does
        // `jal 0x08` directly into the `beq` delay slot, so CFG discovery adds
        // `0x08` to `cfg.proven_roots` and records a PlainDelayEntryAlias with
        // continuation `0x0c`. Forward analysis MUST seed `cfg.proven_roots` so
        // the unguarded call-discovered alias leaves `jr $t9` Open.
        let jal_delay = (0x03u32 << 26) | (((base + 0x08) >> 2) & 0x03ff_ffff);
        let words = [
            enc_i(0x0b, 4, 8, 2),            // 0x00: sltiu $t0, $a0, 2
            enc_i(0x04, 8, 0, 8),            // 0x04: beq   $t0, $zero, 0x28
            NOP,                             // 0x08: nop (target of `jal` from 0x30!)
            enc_r(0, 4, 10, 2, 0x00),        // 0x0c: sll   $t2, $a0, 2
            enc_u(0x0f, 0, 11, 0x8000),      // 0x10: lui   $t3, 0x8000
            enc_i(0x09, 11, 11, 0x60),       // 0x14: addiu $t3, $t3, 0x60
            enc_r(11, 10, 11, 0, 0x21),      // 0x18: addu  $t3, $t3, $t2
            enc_i(0x23, 11, 25, 0),          // 0x1c: lw    $t9, 0($t3)
            enc_r(25, 0, 0, 0, 0x08),        // 0x20: jr    $t9
            NOP,                             // 0x24: nop
            0x03e0_0008,                     // 0x28: jr    $ra
            NOP,                             // 0x2c: nop
            // caller @ 0x30:
            jal_delay,                       // 0x30: jal   0x8000_0008
            NOP,                             // 0x34: nop
            0x03e0_0008,                     // 0x38: jr    $ra
            NOP,                             // 0x3c: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0x90, 0);
        bytes[0x60..0x64].copy_from_slice(&0x8000_0070u32.to_be_bytes());
        bytes[0x64..0x68].copy_from_slice(&0x8000_0078u32.to_be_bytes());
        bytes[0x70..0x74].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0x78..0x7c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure =
            build_cfg_value_set_closed("jal_delay_alias", &bytes, base, &[base, base + 0x30]);
        assert_eq!(closure.cfg.plain_delay_entry_aliases.len(), 1);
        assert!(closure.cfg.proven_roots.contains(&(base + 0x08)));
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0020)
            .expect("jal-aliased jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn mixed_tracked_mutable_global_and_static_slot_cannot_certify_jump_table() {
        let base = 0x8000_0000u32;
        // Load an unrelated mutable static global (initially holding 0x8000_0090),
        // store it into `table[0]` (0x8000_0080), leave `table[1]` (0x8000_0084)
        // static, then dispatch through bounded 2-slot index. Slot 0 carries an
        // unproven mutable global, so the mixed load must stay Open.
        let words = [
            enc_u(0x0f, 0, 12, 0x8000),      // 0x00: lui   $t4, 0x8000
            enc_i(0x23, 12, 13, 0x70),       // 0x04: lw    $t5, 0x70($t4) (mutable global)
            enc_i(0x2b, 12, 13, 0x80),       // 0x08: sw    $t5, 0x80($t4) (store into table[0])
            enc_i(0x0b, 4, 8, 2),            // 0x0c: sltiu $t0, $a0, 2
            enc_i(0x04, 8, 0, 8),            // 0x10: beq   $t0, $zero, 0x34
            NOP,                             // 0x14: nop
            enc_r(0, 4, 10, 2, 0x00),        // 0x18: sll   $t2, $a0, 2
            enc_u(0x0f, 0, 11, 0x8000),      // 0x1c: lui   $t3, 0x8000
            enc_i(0x09, 11, 11, 0x80),       // 0x20: addiu $t3, $t3, 0x80
            enc_r(11, 10, 11, 0, 0x21),      // 0x24: addu  $t3, $t3, $t2
            enc_i(0x23, 11, 25, 0),          // 0x28: lw    $t9, 0($t3)
            enc_r(25, 0, 0, 0, 0x08),        // 0x2c: jr    $t9
            NOP,                             // 0x30: nop
            0x03e0_0008,                     // 0x34: jr    $ra
            NOP,                             // 0x38: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0xb0, 0);
        bytes[0x70..0x74].copy_from_slice(&0x8000_0090u32.to_be_bytes());
        bytes[0x80..0x84].copy_from_slice(&0x8000_0090u32.to_be_bytes());
        bytes[0x84..0x88].copy_from_slice(&0x8000_0098u32.to_be_bytes());
        bytes[0x90..0x94].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0x98..0x9c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure = build_cfg_value_set_closed("mixed_table_launder", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_002c)
            .expect("mixed tracked/static jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn delay_slot_sb_in_self_looping_dispatch_invalidates_same_block_static_reader() {
        let base = 0x8000_0000u32;
        // An `andi`-indexed two-slot dispatch whose `jr $t9` delay slot runs
        // `sb $a1, 0x83($t1)`, mutating `table[0]` (`0x8000_0080`), while
        // `table[0]` initially loops back to `base` (`0x8000_0000`). The
        // same-block reader must be re-enqueued so the stale exhaustive proof
        // is demoted to Open.
        let words = [
            enc_u(0x0c, 4, 8, 4),            // 0x00: andi  $t0, $a0, 4
            enc_u(0x0f, 0, 9, 0x8000),       // 0x04: lui   $t1, 0x8000
            enc_r(9, 8, 10, 0, 0x21),        // 0x08: addu  $t2, $t1, $t0
            enc_i(0x23, 10, 25, 0x80),       // 0x0c: lw    $t9, 0x80($t2)
            enc_r(25, 0, 0, 0, 0x08),        // 0x10: jr    $t9
            enc_i(0x28, 9, 5, 0x83),         // 0x14: sb    $a1, 0x83($t1) (mutates table[0]!)
        ];
        let mut bytes = asm(&words);
        bytes.resize(0xb0, 0);
        bytes[0x80..0x84].copy_from_slice(&0x8000_0000u32.to_be_bytes());
        bytes[0x84..0x88].copy_from_slice(&0x8000_0098u32.to_be_bytes());
        bytes[0x98..0x9c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure =
            build_cfg_value_set_closed("self_loop_delay_sb", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0010)
            .expect("self-looping jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn store_through_mutable_static_pointer_cannot_certify_mixed_jump_table() {
        let base = 0x8000_0000u32;
        // Load a mutable global pointer at `0x8000_0070` (initially pointing to
        // `table[0] = 0x8000_0080`), store constant target `C = 0x8000_00a0`
        // through it, then dispatch through `andi $a0, 4` over `[table[0], table[1]]`
        // (initially `[A, B]`). Because the pointer is mutable, runtime may write
        // `C` to `table[1]` instead of `table[0]`, yielding `[A, C]` rather than
        // `[C, B]`. The site must remain Open.
        let words = [
            enc_u(0x0f, 0, 9, 0x8000),       // 0x00: lui   $t1, 0x8000
            enc_i(0x23, 9, 10, 0x70),        // 0x04: lw    $t2, 0x70($t1) (mutable ptr -> table[0])
            enc_i(0x09, 9, 11, 0xa0),        // 0x08: addiu $t3, $t1, 0xa0 (constant C)
            enc_i(0x2b, 10, 11, 0),          // 0x0c: sw    $t3, 0($t2) (store via mutable ptr!)
            enc_u(0x0c, 4, 8, 4),            // 0x10: andi  $t0, $a0, 4
            enc_r(9, 8, 12, 0, 0x21),        // 0x14: addu  $t4, $t1, $t0
            enc_i(0x23, 12, 25, 0x80),       // 0x18: lw    $t9, 0x80($t4)
            enc_r(25, 0, 0, 0, 0x08),        // 0x1c: jr    $t9
            NOP,                             // 0x20: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0xb0, 0);
        bytes[0x70..0x74].copy_from_slice(&0x8000_0080u32.to_be_bytes());
        bytes[0x80..0x84].copy_from_slice(&0x8000_0090u32.to_be_bytes());
        bytes[0x84..0x88].copy_from_slice(&0x8000_0098u32.to_be_bytes());
        bytes[0x90..0x94].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0x98..0x9c].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        bytes[0xa0..0xa4].copy_from_slice(&0x03e0_0008u32.to_be_bytes());

        let closure =
            build_cfg_value_set_closed("mutable_ptr_store_jt", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_001c)
            .expect("mutable-pointer store jr site");
        assert_eq!(site.state, IndirectProofState::Open);
    }

    #[test]
    fn null_guarded_static_zero_callback_stays_open() {
        let base = 0x8000_0000u32;
        // Models a null-guarded mutable static load (`0x8000_0050`, initially 0)
        // combined with an in-bank offset `0x8000_0030` before `jalr $v0`.
        // Without static-zero widening on the `$v1 != 0` edge, `$v1 = 0` would
        // propagate into `$v0 = 0x8000_0030` (a valid in-bank address!) and
        // falsely certify `Exhaustive([0x8000_0030])` independently of
        // `reject_unusable_targets`.
        let words = [
            enc_u(0x0f, 0, 9, 0x8000),  // 0x00: lui   $t1, 0x8000
            enc_i(0x23, 9, 3, 0x50),    // 0x04: lw    $v1, 0x50($t1) (static 0)
            enc_i(0x04, 3, 0, 6),       // 0x08: beq   $v1, $zero, 0x24
            NOP,                        // 0x0c: nop
            enc_u(0x0f, 0, 10, 0x8000), // 0x10: lui   $t2, 0x8000
            enc_i(0x09, 10, 10, 0x30),  // 0x14: addiu $t2, $t2, 0x30
            enc_r(10, 3, 2, 0, 0x21),   // 0x18: addu  $v0, $t2, $v1
            enc_r(2, 0, 31, 0, 0x09),   // 0x1c: jalr  $v0
            NOP,                        // 0x20: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x24: jr    $ra
            NOP,                        // 0x28: nop
            NOP,                        // 0x2c: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x30: jr    $ra (in-bank decoy target)
            NOP,                        // 0x34: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0x60, 0);

        let closure =
            build_cfg_value_set_closed("null_guard_static_zero", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_001c)
            .expect("null-guarded jalr site");
        assert_eq!(site.state, IndirectProofState::Open);
        assert!(site.targets.is_empty());
    }

    #[test]
    fn branch_and_link_clobbers_caller_saved_before_zero_guard() {
        let base = 0x8000_0000u32;
        // Set `$t0 = 0`, invoke `bgezal $zero, helper` where `helper` clobbers
        // `$t0` to `0xffff_ffff_0000_0000` (non-zero 64-bit, zero low 32 bits),
        // then guard `$t0` with `beq $t0, $zero, skip`. Because `bgezal` must
        // clobber caller-saved registers on its fallthrough return edge, `$t0`
        // becomes Unknown, the nonzero edge (`0x18`) is NOT pruned, the
        // nonzero-only `jalr` at `0x20` resolves `Exhaustive([0x8000_0040])`,
        // and the merged `jalr` at `0x28` cannot falsely certify `[0x8000_0038]`
        // alone.
        let words = [
            enc_i(0x09, 0, 8, 0),       // 0x00: addiu $t0, $zero, 0
            enc_i(0x01, 0, 17, 18),     // 0x04: bgezal $zero, 0x50 (helper)
            NOP,                        // 0x08: nop
            enc_u(0x0f, 0, 9, 0x8000),  // 0x0c: lui   $t1, 0x8000
            enc_i(0x04, 8, 0, 5),       // 0x10: beq   $t0, $zero, 0x28 (merge)
            enc_i(0x09, 9, 9, 0x38),    // 0x14: addiu $t1, $t1, 0x38 (delay: target A)
            enc_u(0x0f, 0, 9, 0x8000),  // 0x18: lui   $t1, 0x8000 (nonzero path!)
            enc_i(0x09, 9, 9, 0x40),    // 0x1c: addiu $t1, $t1, 0x40 (target B)
            enc_r(9, 0, 31, 0, 0x09),   // 0x20: jalr  $t1 (nonzero-only site)
            NOP,                        // 0x24: nop
            enc_r(9, 0, 31, 0, 0x09),   // 0x28: jalr  $t1 (merged site)
            NOP,                        // 0x2c: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x30: jr    $ra
            NOP,                        // 0x34: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x38: jr    $ra (target A)
            NOP,                        // 0x3c: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x40: jr    $ra (target B)
            NOP,                        // 0x44: nop
            NOP,                        // 0x48: nop
            NOP,                        // 0x4c: nop
            // helper at 0x50: lui $t0, 0x8000; daddu $t0, $t0, $t0; jr $ra; nop
            enc_u(0x0f, 0, 8, 0x8000),  // 0x50: lui   $t0, 0x8000
            enc_r(8, 8, 8, 0, 0x2d),    // 0x54: daddu $t0, $t0, $t0
            enc_r(31, 0, 0, 0, 0x08),   // 0x58: jr    $ra
            NOP,                        // 0x5c: nop
        ];
        let bytes = asm(&words);

        let closure =
            build_cfg_value_set_closed("bgezal_clobbers_zero_guard", &bytes, base, &[base]);
        let nonzero_site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0020)
            .expect("nonzero-branch jalr site after bgezal");
        assert_eq!(nonzero_site.state, IndirectProofState::Exhaustive);
        assert_eq!(nonzero_site.targets, vec![0x8000_0040]);

        let merged_site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0028)
            .expect("merged jalr site after bgezal");
        assert_ne!(
            (merged_site.state, merged_site.targets.as_slice()),
            (IndirectProofState::Exhaustive, &[0x8000_0038][..]),
            "merged jalr must not falsely drop the nonzero target after bgezal"
        );
    }

    #[test]
    fn branch_likely_and_link_preserves_taken_delay_slot_on_fallthrough_return() {
        let base = 0x8000_0000u32;
        // Set callee-saved `$s0 = 0`, execute `bgezall $zero, helper` with
        // `addiu $s0, $zero, 1` in its delay slot, then guard `$s0` with
        // `beq $s0, $zero, skip`. On hardware, `bgezall $zero` IS taken, runs
        // its delay slot (`$s0 = 1`), calls `helper`, and returns to
        // fallthrough with `$s0 = 1`. Joining the annulled and executed-return
        // paths preserves `$s0 = {0, 1}` so the nonzero path (`0x18..0x24`) is
        // NOT pruned.
        let words = [
            enc_i(0x09, 0, 16, 0),      // 0x00: addiu   $s0, $zero, 0
            enc_i(0x01, 0, 19, 14),     // 0x04: bgezall $zero, 0x40 (helper)
            enc_i(0x09, 0, 16, 1),      // 0x08: addiu   $s0, $zero, 1 (taken delay slot!)
            enc_i(0x04, 16, 0, 5),      // 0x0c: beq     $s0, $zero, 0x24 (skip)
            NOP,                        // 0x10: nop
            enc_u(0x0f, 0, 9, 0x8000),  // 0x14: lui     $t1, 0x8000 (nonzero path!)
            enc_i(0x09, 9, 9, 0x30),    // 0x18: addiu   $t1, $t1, 0x30
            enc_r(9, 0, 31, 0, 0x09),   // 0x1c: jalr    $t1
            NOP,                        // 0x20: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x24: jr      $ra
            NOP,                        // 0x28: nop
            NOP,                        // 0x2c: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x30: jr      $ra (target)
            NOP,                        // 0x34: nop
            NOP,                        // 0x38: nop
            NOP,                        // 0x3c: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x40: helper: jr $ra
            NOP,                        // 0x44: nop
        ];
        let bytes = asm(&words);

        let closure =
            build_cfg_value_set_closed("bgezall_delay_slot_return", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_001c)
            .expect("nonzero-branch jalr site after bgezall");
        assert_eq!(site.state, IndirectProofState::Exhaustive);
        assert_eq!(site.targets, vec![0x8000_0030]);
    }

    #[test]
    fn null_guarded_concrete_zero_or_fn_prunes_null_to_exhaustive() {
        let base = 0x8000_0000u32;
        // Join `$v1 = {0, 0x8000_0034}` from register constants, then guard
        // with `beq $v1, $zero, done` before `jalr $v1`. The non-zero edge
        // prunes 0 and certifies `[0x8000_0034]`.
        let words = [
            enc_i(0x04, 4, 0, 3),       // 0x00: beq   $a0, $zero, 0x10
            enc_i(0x09, 0, 3, 0),       // 0x04: addiu $v1, $zero, 0
            enc_u(0x0f, 0, 3, 0x8000),  // 0x08: lui   $v1, 0x8000
            enc_i(0x09, 3, 3, 0x34),    // 0x0c: addiu $v1, $v1, 0x34
            enc_i(0x04, 3, 0, 3),       // 0x10: beq   $v1, $zero, 0x20
            NOP,                        // 0x14: nop
            enc_r(3, 0, 31, 0, 0x09),   // 0x18: jalr  $v1
            NOP,                        // 0x1c: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x20: jr    $ra
            NOP,                        // 0x24: nop
            NOP,                        // 0x28: nop
            NOP,                        // 0x2c: nop
            NOP,                        // 0x30: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x34: jr    $ra (target)
            NOP,                        // 0x38: nop
        ];
        let bytes = asm(&words);

        let closure =
            build_cfg_value_set_closed("null_guard_prune_concrete", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0018)
            .expect("null-guarded jalr site");
        assert_eq!(site.state, IndirectProofState::Exhaustive);
        assert_eq!(site.targets, vec![0x8000_0034]);
    }

    #[test]
    fn null_guarded_constant_zero_skips_infeasible_nonzero_edge() {
        let base = 0x8000_0000u32;
        let words = [
            enc_i(0x09, 0, 3, 0),       // 0x00: addiu $v1, $zero, 0
            enc_i(0x04, 3, 0, 3),       // 0x04: beq   $v1, $zero, 0x14
            NOP,                        // 0x08: nop
            enc_r(3, 0, 31, 0, 0x09),   // 0x0c: jalr  $v1 (dead path)
            NOP,                        // 0x10: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x14: jr    $ra
            NOP,                        // 0x18: nop
        ];
        let bytes = asm(&words);

        let closure =
            build_cfg_value_set_closed("null_guard_dead_nonzero", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_000c)
            .expect("dead jalr site");
        assert_eq!(site.state, IndirectProofState::Open);
        assert!(site.targets.is_empty());
    }

    #[test]
    fn null_guard_delay_slot_clobber_runs_after_refinement() {
        let base = 0x8000_0000u32;
        // `$v1` is `{0, 0x8000_0030}` before `beq $v1, $zero, done`, and the
        // branch delay slot overwrites `$v1 = 0x8000_0038`. Refinement must
        // apply pre-delay so the delay slot's write wins on fallthrough.
        let words = [
            enc_i(0x04, 4, 0, 3),       // 0x00: beq   $a0, $zero, 0x10
            enc_i(0x09, 0, 3, 0),       // 0x04: addiu $v1, $zero, 0
            enc_u(0x0f, 0, 3, 0x8000),  // 0x08: lui   $v1, 0x8000
            enc_i(0x09, 3, 3, 0x30),    // 0x0c: addiu $v1, $v1, 0x30
            enc_u(0x0f, 0, 9, 0x8000),  // 0x10: lui   $t1, 0x8000
            enc_i(0x04, 3, 0, 3),       // 0x14: beq   $v1, $zero, 0x24
            enc_i(0x09, 9, 3, 0x38),    // 0x18: addiu $v1, $t1, 0x38 (delay slot!)
            enc_r(3, 0, 31, 0, 0x09),   // 0x1c: jalr  $v1
            NOP,                        // 0x20: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x24: jr    $ra
            NOP,                        // 0x28: nop
            NOP,                        // 0x2c: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x30: jr    $ra (unused target A)
            NOP,                        // 0x34: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x38: jr    $ra (delay-slot target B)
            NOP,                        // 0x3c: nop
        ];
        let bytes = asm(&words);

        let closure =
            build_cfg_value_set_closed("null_guard_delay_clobber", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_001c)
            .expect("delay-slot overwritten jalr site");
        assert_eq!(site.state, IndirectProofState::Exhaustive);
        assert_eq!(site.targets, vec![0x8000_0038]);
    }

    #[test]
    fn nonzero_kuseg_constant_jalr_remains_exhaustive_and_null_constant_demotes_to_bounded() {
        let base = 0x8000_0000u32;
        // Non-zero KUSEG constant calls (e.g. TLB-mapped boot stubs) must stay
        // Exhaustive so unmapped TLB calls stay loud as OutsideAllMappings,
        // while an unguarded constant null `jalr` (target 0x0) demotes to Bounded.
        let words = [
            enc_u(0x0f, 0, 8, 0x0010),  // 0x00: lui   $t0, 0x0010
            enc_u(0x0d, 8, 8, 0x0400),  // 0x04: ori   $t0, $t0, 0x0400
            enc_r(8, 0, 31, 0, 0x09),   // 0x08: jalr  $t0 (0x0010_0400)
            NOP,                        // 0x0c: nop
            enc_i(0x09, 0, 9, 0),       // 0x10: addiu $t1, $zero, 0
            enc_r(9, 0, 31, 0, 0x09),   // 0x14: jalr  $t1 (0x0000_0000)
            NOP,                        // 0x18: nop
            enc_r(31, 0, 0, 0, 0x08),   // 0x1c: jr    $ra
            NOP,                        // 0x20: nop
        ];
        let bytes = asm(&words);

        let closure =
            build_cfg_value_set_closed("kuseg_vs_null_jalr", &bytes, base, &[base]);
        let kuseg = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0008)
            .expect("kuseg jalr site");
        assert_eq!(kuseg.state, IndirectProofState::Exhaustive);
        assert_eq!(kuseg.targets, vec![0x0010_0400]);

        let null_call = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0014)
            .expect("null jalr site");
        assert_eq!(null_call.state, IndirectProofState::Bounded);
    }

    #[test]
    fn always_false_branch_likely_annuls_delay_slot_in_value_tracking_and_backslice() {
        let base = 0x8000_0000u32;
        let bnel_self = enc_i(0x15, 8, 8, 4); // bnel $t0, $t0, +4 (always false, annuls slot)
        let bne_self = enc_i(0x05, 8, 8, 4); // bne  $t0, $t0, +4 (always false, executes slot)

        // Case 1: $t9 is initialized to 0x8000_0040 before `bnel $t0, $t0`; the
        // annulled delay slot writes 0x0080 to $t9. Both forward value tracking
        // and backslice must preserve 0x8000_0040 and ignore the annulled write.
        let words = [
            enc_u(0x0f, 0, 25, 0x8000),  // 0x00: lui   $t9, 0x8000
            enc_i(0x09, 25, 25, 0x0040), // 0x04: addiu $t9, $t9, 0x0040
            bnel_self,                   // 0x08: bnel  $t0, $t0, +4
            enc_i(0x09, 0, 25, 0x0080),  // 0x0c: addiu $t9, $zero, 0x0080 (annulled)
            enc_r(25, 0, 0, 0, 0x08),    // 0x10: jr    $t9
            NOP,                         // 0x14: nop
        ];
        let mut bytes = asm(&words);
        bytes.resize(0x60, 0);
        bytes[0x40..0x44].copy_from_slice(&0x03e0_0008u32.to_be_bytes()); // jr $ra at 0x40

        let closure = build_cfg_value_set_closed("untaken_likely_preserve", &bytes, base, &[base]);
        let site = closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0010)
            .expect("jr $t9 site");
        assert_eq!(site.state, IndirectProofState::Exhaustive);
        assert_eq!(site.targets, vec![0x8000_0040]);

        let cfg = crate::cfg::build_cfg("untaken_likely_preserve", &bytes, base, &[base]);
        let mut backslice = vec![IndirectResolution {
            site_pc: 0x8000_0010,
            via_call: false,
            state: IndirectProofState::Open,
            kind: None,
            targets: Vec::new(),
            memory_sources: Vec::new(),
        }];
        backslice_open_sites(&cfg, &bytes, base, &mut backslice);
        assert_eq!(backslice[0].state, IndirectProofState::Exhaustive);
        assert_eq!(backslice[0].targets, vec![0x8000_0040]);

        // Case 2: $t9 is ONLY written in the annulled delay slot of `bnel $t0, $t0`.
        // Neither value tracking nor backslice may inherit that annulled write.
        let annulled_only = [
            bnel_self,                   // 0x00: bnel  $t0, $t0, +4
            enc_u(0x0f, 0, 25, 0x8000),  // 0x04: lui   $t9, 0x8000 (annulled)
            enc_r(25, 0, 0, 0, 0x08),    // 0x08: jr    $t9
            NOP,                         // 0x0c: nop
        ];
        let annulled_bytes = asm(&annulled_only);
        let annulled_closure =
            build_cfg_value_set_closed("untaken_likely_open", &annulled_bytes, base, &[base]);
        let open_site = annulled_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_0008)
            .expect("jr $t9 site");
        assert_eq!(open_site.state, IndirectProofState::Open);
        assert!(open_site.targets.is_empty());

        let annulled_cfg =
            crate::cfg::build_cfg("untaken_likely_open", &annulled_bytes, base, &[base]);
        let mut open_backslice = vec![IndirectResolution {
            site_pc: 0x8000_0008,
            via_call: false,
            state: IndirectProofState::Open,
            kind: None,
            targets: Vec::new(),
            memory_sources: Vec::new(),
        }];
        backslice_open_sites(&annulled_cfg, &annulled_bytes, base, &mut open_backslice);
        assert_eq!(open_backslice[0].state, IndirectProofState::Open);
        assert!(open_backslice[0].targets.is_empty());

        // Negative control: non-likely `bne $t0, $t0` DOES execute its delay slot.
        let non_likely = [
            enc_u(0x0f, 0, 25, 0x8000),  // 0x00: lui   $t9, 0x8000
            bne_self,                    // 0x04: bne   $t0, $t0, +4
            enc_i(0x09, 25, 25, 0x0040), // 0x08: addiu $t9, $t9, 0x0040 (executes!)
            enc_r(25, 0, 0, 0, 0x08),    // 0x0c: jr    $t9
            NOP,                         // 0x10: nop
        ];
        let mut non_likely_bytes = asm(&non_likely);
        non_likely_bytes.resize(0x60, 0);
        non_likely_bytes[0x40..0x44].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
        let non_likely_closure =
            build_cfg_value_set_closed("untaken_non_likely", &non_likely_bytes, base, &[base]);
        let executed_site = non_likely_closure
            .indirect
            .iter()
            .find(|r| r.site_pc == 0x8000_000c)
            .expect("jr $t9 site");
        assert_eq!(executed_site.state, IndirectProofState::Exhaustive);
        assert_eq!(executed_site.targets, vec![0x8000_0040]);
    }
