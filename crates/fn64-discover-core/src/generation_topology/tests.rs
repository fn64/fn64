    use super::*;
    use crate::dense_aot_pack::{build_dense_aot_pack_v1, DenseAotGenerationInput};
    use crate::facts::{
        function_entry_subject, BankAddr, CandidateDetector, Fact, FactDb, FunctionEntryEvidence,
        ProloguePattern, ProofState, RomAddressSpace,
    };
    use crate::snapshot::{compose_materialized_banks_catalog_bound_v1, MaterializedBankInput};
    use fn64_cpu_runtime::{
        BackedExecutableSpanV1, BankId, GuestPc, PrecompiledGenerationBackingEvidenceV1,
        PrecompiledGenerationEvidenceV1, PrecompiledShard,
    };

    const BOOT: u32 = 0x8000_0400;
    const OVERLAY: u32 = 0x8000_1400;
    const RESIDENT_ID_DOMAIN: &[u8] = b"fn64:block-boot-resident-tail-generation:v1:";

    fn fixture() -> (NormalizedRom, DenseAotPackV1, Vec<OverlayLoadRecipeV1>) {
        let mut raw = vec![0u8; 0x5000];
        raw[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        raw[8..12].copy_from_slice(&BOOT.to_be_bytes());
        for (index, byte) in raw[0x1000..0x3040].iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(17);
        }
        let rom = crate::normalize(&raw).unwrap();
        let inputs = [
            DenseAotGenerationInput {
                name: "boot",
                source_rom_start: 0x1000,
                source_rom_end: 0x3000,
                load_start: BOOT,
                text_start: BOOT,
                text_end: BOOT + 0x2000,
                data_start: BOOT + 0x2000,
                data_end: BOOT + 0x2000,
                bss_start: BOOT + 0x2000,
                bss_end: BOOT + 0x2000,
            },
            DenseAotGenerationInput {
                name: "overlay_a",
                source_rom_start: 0x3000,
                // Generation covers TEXT only (0x10), not the whole image.
                source_rom_end: 0x3010,
                load_start: OVERLAY,
                text_start: OVERLAY,
                text_end: OVERLAY + 0x10,
                data_start: OVERLAY + 0x10,
                data_end: OVERLAY + 0x20,
                bss_start: OVERLAY + 0x20,
                bss_end: BOOT + 0x2040,
            },
            DenseAotGenerationInput {
                name: "overlay_b",
                source_rom_start: 0x3020,
                source_rom_end: 0x3030,
                load_start: OVERLAY + 0x40,
                text_start: OVERLAY + 0x40,
                text_end: OVERLAY + 0x50,
                data_start: OVERLAY + 0x50,
                data_end: OVERLAY + 0x60,
                bss_start: OVERLAY + 0x60,
                bss_end: BOOT + 0x2080,
            },
        ];
        let pack = build_dense_aot_pack_v1(&rom, &inputs).unwrap();
        let recipes = pack
            .generations
            .iter()
            .skip(1)
            .enumerate()
            .map(|(index, generation)| OverlayLoadRecipeV1 {
                schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
                descriptor_rom_offset: 0x200 + index as u32 * 0x24,
                rom_start: generation.source_rom_start,
                rom_end: generation.source_rom_end,
                load_start: generation.load_start,
                text_start: generation.text_start,
                text_end: generation.text_end,
                data_start: generation.data_start,
                data_end: generation.data_end,
                bss_start: generation.bss_start,
                bss_end: generation.bss_end,
                loaded_sha256: generation.loaded_sha256.clone(),
                text_sha256: generation.loaded_sha256.clone(),
            })
            .collect();
        (rom, pack, recipes)
    }

    fn transfer_fixture_with_conflicts(
        delay_word: u32,
        alter_overlay_a: bool,
        alter_overlay_b: bool,
        kind: ExactTransferKindV1,
    ) -> (
        NormalizedRom,
        DenseAotPackV1,
        GenerationTopologyV1,
        BackedGenerationCatalogEvidenceV1,
        [u8; 32],
        ExactTransferRequestV1,
    ) {
        const RESIDENT_END: u32 = BOOT + 0x1400;
        const OVERLAY_LEN: u32 = 0x800;
        const SOURCE: u32 = OVERLAY + 4;
        const TARGET: u32 = OVERLAY + OVERLAY_LEN - 8;
        let mut raw = vec![0u8; 0x5000];
        raw[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        raw[8..12].copy_from_slice(&BOOT.to_be_bytes());
        for (index, byte) in raw[0x1000..0x2400].iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(17).wrapping_add(3);
        }
        let resident_source_pc = 0x1000usize + usize::try_from(SOURCE - BOOT).unwrap();
        let transfer_opcode = match kind {
            ExactTransferKindV1::Call => 0x0c00_0000,
            ExactTransferKindV1::Jump => 0x0800_0000,
        };
        raw[resident_source_pc..resident_source_pc + 4]
            .copy_from_slice(&(transfer_opcode | ((TARGET >> 2) & 0x03ff_ffff)).to_be_bytes());
        raw[resident_source_pc + 4..resident_source_pc + 8]
            .copy_from_slice(&delay_word.to_be_bytes());
        let resident_overlap = raw[0x2000..0x2400].to_vec();
        raw[0x3000..0x3400].copy_from_slice(&resident_overlap);
        raw[0x3800..0x3c00].copy_from_slice(&resident_overlap);
        if alter_overlay_a {
            raw[0x3000] ^= 1;
        }
        if alter_overlay_b {
            raw[0x3800] ^= 1;
        }
        for rom_start in [0x3000usize, 0x3800] {
            let target_offset = usize::try_from(TARGET - OVERLAY).unwrap();
            raw[rom_start + target_offset..rom_start + target_offset + 4]
                .copy_from_slice(&0x03e0_0008u32.to_be_bytes());
            raw[rom_start + target_offset + 4..rom_start + target_offset + 8]
                .copy_from_slice(&0u32.to_be_bytes());
        }
        let rom = crate::normalize(&raw).unwrap();
        let inputs = [
            DenseAotGenerationInput {
                name: "boot",
                source_rom_start: 0x1000,
                source_rom_end: 0x2400,
                load_start: BOOT,
                text_start: BOOT,
                text_end: RESIDENT_END,
                data_start: RESIDENT_END,
                data_end: RESIDENT_END,
                bss_start: RESIDENT_END,
                bss_end: RESIDENT_END,
            },
            DenseAotGenerationInput {
                name: "overlay_a",
                source_rom_start: 0x3000,
                source_rom_end: 0x3800,
                load_start: OVERLAY,
                text_start: OVERLAY,
                text_end: OVERLAY + OVERLAY_LEN,
                data_start: OVERLAY + OVERLAY_LEN,
                data_end: OVERLAY + OVERLAY_LEN,
                bss_start: OVERLAY + OVERLAY_LEN,
                bss_end: OVERLAY + OVERLAY_LEN,
            },
            DenseAotGenerationInput {
                name: "overlay_b",
                source_rom_start: 0x3800,
                source_rom_end: 0x4000,
                load_start: OVERLAY,
                text_start: OVERLAY,
                text_end: OVERLAY + OVERLAY_LEN,
                data_start: OVERLAY + OVERLAY_LEN,
                data_end: OVERLAY + OVERLAY_LEN,
                bss_start: OVERLAY + OVERLAY_LEN,
                bss_end: OVERLAY + OVERLAY_LEN,
            },
        ];
        let pack = build_dense_aot_pack_v1(&rom, &inputs).unwrap();
        let recipes = pack
            .generations
            .iter()
            .skip(1)
            .enumerate()
            .map(|(index, generation)| OverlayLoadRecipeV1 {
                schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
                descriptor_rom_offset: 0x200 + index as u32 * 0x24,
                rom_start: generation.source_rom_start,
                rom_end: generation.source_rom_end,
                load_start: generation.load_start,
                text_start: generation.text_start,
                text_end: generation.text_end,
                data_start: generation.data_start,
                data_end: generation.data_end,
                bss_start: generation.bss_start,
                bss_end: generation.bss_end,
                loaded_sha256: generation.loaded_sha256.clone(),
                text_sha256: generation.loaded_sha256.clone(),
            })
            .collect::<Vec<_>>();
        let topology =
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes)
                .unwrap();
        let mut generations = topology
            .generations
            .iter()
            .enumerate()
            .map(|(index, generation)| PrecompiledGenerationEvidenceV1 {
                generation: fn64_cpu_runtime::GenerationId::new(generation.generation_id),
                image_start: GuestPc::new(generation.image_start),
                image_end: GuestPc::new(generation.image_end),
                invalidation_start: GuestPc::new(generation.invalidation_start),
                invalidation_end: GuestPc::new(generation.invalidation_end),
                expected_sha256: parse_sha256(&generation.image_sha256).unwrap(),
                shards: vec![PrecompiledShard::new(
                    BankId::new(index as u64 + 1),
                    GuestPc::new(generation.image_start),
                    GuestPc::new(generation.image_end),
                )
                .unwrap()],
            })
            .collect::<Vec<_>>();
        generations.sort_by_key(|generation| generation.generation.get());
        let mut backings = topology
            .generations
            .iter()
            .map(|generation| PrecompiledGenerationBackingEvidenceV1 {
                generation: fn64_cpu_runtime::GenerationId::new(generation.generation_id),
                spans: vec![BackedExecutableSpanV1::new(
                    GuestPc::new(generation.invalidation_start),
                    generation.invalidation_start & 0x007f_ffff,
                    generation.invalidation_end - generation.invalidation_start,
                )
                .unwrap()],
            })
            .collect::<Vec<_>>();
        backings.sort_by_key(|backing| backing.generation.get());
        let catalog = BackedGenerationCatalogEvidenceV1 {
            schema: BACKED_GENERATION_CATALOG_EVIDENCE_SCHEMA_V1.to_owned(),
            generations,
            backings,
            active_segments: Vec::new(),
        };
        let digest = catalog_definition_sha256_v1(&catalog);
        (
            rom,
            pack,
            topology,
            catalog,
            digest,
            ExactTransferRequestV1 {
                source_bank: "boot".to_owned(),
                source_pc: SOURCE,
                kind,
                target_pc: TARGET,
            },
        )
    }

    fn transfer_fixture(
        delay_word: u32,
    ) -> (
        NormalizedRom,
        DenseAotPackV1,
        GenerationTopologyV1,
        BackedGenerationCatalogEvidenceV1,
        [u8; 32],
        ExactTransferRequestV1,
    ) {
        transfer_fixture_with_conflicts(delay_word, false, true, ExactTransferKindV1::Call)
    }

    fn prove_transfer_bank(
        facts: &mut FactDb,
        bank: &str,
        rom_start: u32,
        va_start: u32,
        byte_len: u32,
        entry: Option<u32>,
    ) {
        let mapping = facts.insert(Fact::RomMapping {
            bank: bank.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start,
            rom_end: rom_start + byte_len,
            va_start,
            va_end: va_start + byte_len,
        });
        facts
            .conclude(
                format!("bank:{bank}"),
                ProofState::Proven,
                vec![mapping],
                "catalog_transfer_test_mapping",
            )
            .unwrap();
        if let Some(entry) = entry {
            let target = BankAddr::new(bank, entry);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: target.clone(),
                detector: CandidateDetector::ProloguePattern,
                evidence: FunctionEntryEvidence::Prologue {
                    stack_adjust: target.clone(),
                    frame_size: 16,
                    pattern: ProloguePattern::LeafWithMatchedRestore,
                    corroborating_site: BankAddr::new(bank, entry + 4),
                },
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&target),
                    ProofState::Proven,
                    vec![claim],
                    "catalog_transfer_test_entry",
                )
                .unwrap();
        }
    }

    #[test]
    fn derives_exact_topology_deterministically() {
        let (rom, pack, recipes) = fixture();
        let first = build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes)
            .unwrap();
        assert_eq!(
            first,
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes)
                .unwrap()
        );
        assert_eq!(
            (
                first.immutable_prefix.va_start,
                first.immutable_prefix.va_end
            ),
            (BOOT, OVERLAY)
        );
        assert_eq!(first.generations.len(), 3);
        let resident = first
            .generations
            .iter()
            .find(|generation| generation.role == CatalogGenerationRoleV1::ResidentTail)
            .unwrap();
        assert_eq!(
            (resident.image_start, resident.image_end),
            (OVERLAY, BOOT + 0x2000)
        );
        assert_eq!(resident.invalidation_end, BOOT + 0x2080);
        assert!(valid_sha256(&first.topology_sha256));
    }

    #[test]
    fn resident_span_conflict_is_physical_and_fails_closed() {
        let (rom, pack, recipes) = fixture();
        let topology =
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes)
                .unwrap();
        let arena_end = BOOT + 0x2080;

        assert_eq!(topology.resident_span_conflict_v1(0x8020_0000, 0x8020_0100), None);
        assert_eq!(topology.resident_span_conflict_v1(arena_end, arena_end + 0x40), None);
        assert_eq!(topology.resident_span_conflict_v1(BOOT, OVERLAY), None);

        let Some(ResidentSpanConflictV1::AliasesGeneration(generation)) =
            topology.resident_span_conflict_v1(arena_end - 4, arena_end + 0x40)
        else {
            panic!("a span reaching into the shared-slot arena must conflict");
        };
        assert!(generation.invalidation_end > arena_end - 4);

        let kseg1 = |va: u32| va - 0x8000_0000 + 0xa000_0000;
        assert!(matches!(
            topology.resident_span_conflict_v1(kseg1(OVERLAY + 0x30), kseg1(OVERLAY + 0x34)),
            Some(ResidentSpanConflictV1::AliasesGeneration(_))
        ));
        assert_eq!(
            topology.resident_span_conflict_v1(0x0000_1000, 0x0000_2000),
            Some(ResidentSpanConflictV1::NotDirectMapped)
        );
        assert_eq!(
            topology.resident_span_conflict_v1(0x8020_0000, 0x8020_0000),
            Some(ResidentSpanConflictV1::NotDirectMapped)
        );
        assert_eq!(
            topology.resident_span_conflict_v1(0x9fff_fffc, 0xa000_0004),
            Some(ResidentSpanConflictV1::NotDirectMapped)
        );
        assert_eq!(topology.resident_span_conflict_v1(0x9fff_f000, 0xa000_0000), None);
    }

    #[test]
    fn admitted_overlay_outside_the_topology_still_conflicts() {
        let (rom, pack, recipes) = fixture();
        let topology =
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes)
                .unwrap();
        let mut uncomposed = recipes[0].clone();
        uncomposed.load_start = 0x8030_0000;
        uncomposed.bss_end = 0x8030_2000;
        let mut admitted = recipes.clone();
        admitted.push(uncomposed);

        let (start, end) = (0x8030_1000, 0x8030_1100);
        assert_eq!(topology.resident_span_conflict_v1(start, end), None);
        assert!(matches!(
            admitted_overlay_span_conflict_v1(&admitted, start, end),
            Some(ResidentSpanConflictV1::AliasesAdmittedOverlay(recipe)) if recipe.load_start == 0x8030_0000
        ));
        assert!(matches!(
            admitted_overlay_span_conflict_v1(&admitted, start | 0x2000_0000, end | 0x2000_0000),
            Some(ResidentSpanConflictV1::AliasesAdmittedOverlay(_))
        ));
        assert_eq!(admitted_overlay_span_conflict_v1(&admitted, 0x8040_0000, 0x8040_0100), None);
        assert_eq!(
            admitted_overlay_span_conflict_v1(&admitted, 0x0040_0000, 0x0040_0100),
            Some(ResidentSpanConflictV1::NotDirectMapped)
        );
    }

    #[test]
    fn resident_identity_matches_selected_build_byte_rule() {
        let image_sha256 = [0x5au8; 32];
        let actual = resident_tail_generation_id_v1(
            RESIDENT_ID_DOMAIN,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            0x800e_1b90,
            0x8010_0400,
            0x800e_1b90,
            0x8017_1a60,
            image_sha256,
        );
        let mut expected = Sha256::new();
        expected.update(RESIDENT_ID_DOMAIN);
        let rom = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        expected.update((rom.len() as u64).to_be_bytes());
        expected.update(rom.as_bytes());
        for value in [0x800e_1b90u32, 0x8010_0400, 0x800e_1b90, 0x8017_1a60] {
            expected.update(value.to_be_bytes());
        }
        expected.update(image_sha256);
        assert_eq!(
            actual,
            u64::from_be_bytes(expected.finalize()[..8].try_into().unwrap())
        );
    }

    #[test]
    fn rejects_recipe_dense_disagreement() {
        let (rom, pack, mut recipes) = fixture();
        // A generation is identified by its TEXT digest now, so corrupt that:
        // `loaded_sha256` covers the whole loaded image and no longer decides
        // whether a dense generation matches its recipe.
        recipes[1].text_sha256.replace_range(..1, "f");
        assert_eq!(
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes,),
            Err(GenerationTopologyError::OverlayRecipeMismatch { index: 1 })
        );
    }

    #[test]
    fn rejects_dense_identity_not_rebuilt_from_rom() {
        let (rom, mut pack, recipes) = fixture();
        pack.generations[1].bank_id ^= 1;
        assert_eq!(
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes,),
            Err(GenerationTopologyError::DensePackMismatch)
        );
    }

    /// Build a consistent pack+recipe pair from arbitrary overlay dense inputs,
    /// so a fixture may vary overlay geometry without desynchronizing the two
    /// sides `overlay_matches` compares.
    fn fixture_with_overlays(
        overlays: &[DenseAotGenerationInput<'static>],
    ) -> (NormalizedRom, DenseAotPackV1, Vec<OverlayLoadRecipeV1>) {
        let mut raw = vec![0u8; 0x5000];
        raw[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        raw[8..12].copy_from_slice(&BOOT.to_be_bytes());
        for (index, byte) in raw[0x1000..0x3040].iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(17);
        }
        let rom = crate::normalize(&raw).unwrap();
        let mut inputs = vec![DenseAotGenerationInput {
            name: "boot",
            source_rom_start: 0x1000,
            source_rom_end: 0x3000,
            load_start: BOOT,
            text_start: BOOT,
            text_end: BOOT + 0x2000,
            data_start: BOOT + 0x2000,
            data_end: BOOT + 0x2000,
            bss_start: BOOT + 0x2000,
            bss_end: BOOT + 0x2000,
        }];
        inputs.extend(overlays.iter().cloned());
        let pack = build_dense_aot_pack_v1(&rom, &inputs).unwrap();
        let recipes = pack
            .generations
            .iter()
            .skip(1)
            .enumerate()
            .map(|(index, generation)| OverlayLoadRecipeV1 {
                schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
                descriptor_rom_offset: 0x200 + index as u32 * 0x24,
                rom_start: generation.source_rom_start,
                rom_end: generation.source_rom_end,
                load_start: generation.load_start,
                text_start: generation.text_start,
                text_end: generation.text_end,
                data_start: generation.data_start,
                data_end: generation.data_end,
                bss_start: generation.bss_start,
                bss_end: generation.bss_end,
                loaded_sha256: generation.loaded_sha256.clone(),
                text_sha256: generation.loaded_sha256.clone(),
            })
            .collect();
        (rom, pack, recipes)
    }

    #[test]
    fn resident_split_uses_only_overlays_that_displace_resident_bytes() {
        let overlay = |name, source, load_start, bss_end| DenseAotGenerationInput {
            name,
            source_rom_start: source,
            source_rom_end: source + 0x10,
            load_start,
            text_start: load_start,
            text_end: load_start + 0x10,
            data_start: load_start + 0x10,
            data_end: load_start + 0x10,
            bss_start: load_start + 0x10,
            bss_end,
        };
        let below = overlay("below", 0x3000, BOOT - 0x20, BOOT);
        let above = overlay("above", 0x3020, BOOT + 0x2000, BOOT + 0x2010);
        let (rom, pack, recipes) = fixture_with_overlays(&[below.clone(), above.clone()]);
        let analysis = build_generation_geometry_analysis_v1(
            &rom,
            &pack,
            "boot",
            RESIDENT_ID_DOMAIN,
            &recipes,
            GenerationGeometryStateSpaceLimits::default(),
        )
        .unwrap();
        let topology = analysis.topology();
        assert_eq!(topology.immutable_prefix.va_end, BOOT + 0x2000);
        assert!(topology
            .generations
            .iter()
            .all(|generation| { generation.role == CatalogGenerationRoleV1::Overlay }));
        assert!(analysis
            .state_space()
            .states
            .iter()
            .any(|state| state.active_segments.is_empty()));
        assert!(analysis.pcs_may_coexist_by_geometry_v1("boot", BOOT, "above", BOOT + 0x2000));
        crate::runtime_generation_catalog::build_backed_dense_generation_catalog_v1(
            &rom, &pack, topology,
        )
        .unwrap();

        // Disjoint loads must not extend an intersecting load's resident tail.
        let middle = overlay("middle", 0x3030, OVERLAY, OVERLAY + 0x20);
        let (rom, pack, recipes) = fixture_with_overlays(&[below, middle, above]);
        let topology =
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes).unwrap();
        assert_eq!(topology.immutable_prefix.va_end, OVERLAY);
        let tail = &topology.generations[0];
        assert_eq!(tail.role, CatalogGenerationRoleV1::ResidentTail);
        assert_eq!(
            (tail.image_start, tail.image_end),
            (OVERLAY, OVERLAY + 0x20)
        );
        assert_eq!(tail.invalidation_end, OVERLAY + 0x20);

        // A write that starts below the boot image can still displace its head.
        let crossing = overlay("crossing", 0x3000, BOOT - 0x10, BOOT + 0x10);
        let (rom, pack, recipes) = fixture_with_overlays(&[crossing]);
        let topology =
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes).unwrap();
        assert_eq!(topology.immutable_prefix.va_end, BOOT);
        let tail = &topology.generations[0];
        assert_eq!((tail.image_start, tail.image_end), (BOOT, BOOT + 0x10));
        assert_eq!(tail.invalidation_start, BOOT);
        crate::runtime_generation_catalog::build_backed_dense_generation_catalog_v1(
            &rom, &pack, &topology,
        )
        .unwrap();
    }

    /// The measured WCW/nWo Revenge and WCW vs nWo World Tour geometry (M1b
    /// two-overlay swap pair): both overlay images load at ONE VA inside the
    /// resident bank, and their invalidation union stops SHORT of
    /// `resident.load_end`, because that end is the fixed 1 MiB IPL3 boot copy
    /// -- a hardware constant no game's overlays are obliged to reach.
    ///
    /// This used to be rejected as `InvalidResidentSplit`. The resident tail's
    /// image is now clamped to where overlays actually stop writing, leaving
    /// the trailing resident span immutable rather than folding it into a
    /// generation whose invalidation could not cover it.
    #[test]
    fn swap_pair_union_short_of_resident_end_clamps_the_tail_image() {
        // Both overlays at OVERLAY, union bss_end at BOOT + 0x1800, which is
        // strictly between the split (BOOT + 0x1400) and the resident end
        // (BOOT + 0x2000): Revenge's shape in miniature.
        let (rom, pack, recipes) = fixture_with_overlays(&[
            DenseAotGenerationInput {
                name: "overlay_a",
                source_rom_start: 0x3000,
                // A generation spans its TEXT (0x10), not the whole image.
                source_rom_end: 0x3010,
                load_start: OVERLAY,
                text_start: OVERLAY,
                text_end: OVERLAY + 0x10,
                data_start: OVERLAY + 0x10,
                data_end: OVERLAY + 0x20,
                bss_start: OVERLAY + 0x20,
                bss_end: BOOT + 0x1780,
            },
            DenseAotGenerationInput {
                name: "overlay_b",
                source_rom_start: 0x3020,
                // A generation spans its TEXT (0x10), not the whole image.
                source_rom_end: 0x3030,
                load_start: OVERLAY,
                text_start: OVERLAY,
                text_end: OVERLAY + 0x10,
                data_start: OVERLAY + 0x10,
                data_end: OVERLAY + 0x20,
                bss_start: OVERLAY + 0x20,
                bss_end: BOOT + 0x1800,
            },
        ]);
        let topology =
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes).unwrap();

        // The swap pair shares one VA, so the immutable prefix still ends at
        // the single split.
        assert_eq!(
            (
                topology.immutable_prefix.va_start,
                topology.immutable_prefix.va_end
            ),
            (BOOT, OVERLAY)
        );
        let resident = topology
            .generations
            .iter()
            .find(|generation| generation.role == CatalogGenerationRoleV1::ResidentTail)
            .unwrap();
        // Clamped to the union end, NOT to resident.load_end (BOOT + 0x2000).
        assert_eq!(
            (resident.image_start, resident.image_end),
            (OVERLAY, BOOT + 0x1800)
        );
        // The runtime invariant this clamp exists to preserve:
        // `PrecompiledGeneration::new` rejects invalidation that does not
        // contain the image.
        assert!(resident.invalidation_start <= resident.image_start);
        assert!(resident.invalidation_end >= resident.image_end);
        assert_eq!(resident.invalidation_end, BOOT + 0x1800);

        // The trailing resident span is owned by no generation: it is
        // immutable, exactly like the pre-split prefix.
        assert!(!topology.generations.iter().any(|generation| {
            generation.image_start <= BOOT + 0x1900 && BOOT + 0x1900 < generation.image_end
        }));

        // And the whole topology still builds a real runtime catalog, which is
        // what the old guard was indirectly protecting.
        crate::runtime_generation_catalog::build_backed_dense_generation_catalog_v1(
            &rom, &pack, &topology,
        )
        .unwrap();
    }

    #[test]
    fn overlay_invalidation_end_must_cover_its_image() {
        let (rom, _, _) = fixture();
        // bss_end below load_start is exactly the shape that would clamp the
        // tail to nothing, and the dense pack refuses to build it at all.
        assert!(build_dense_aot_pack_v1(
            &rom,
            &[DenseAotGenerationInput {
                name: "overlay_a",
                source_rom_start: 0x3000,
                source_rom_end: 0x3020,
                load_start: OVERLAY,
                text_start: OVERLAY,
                text_end: OVERLAY + 0x10,
                data_start: OVERLAY + 0x10,
                data_end: OVERLAY + 0x20,
                bss_start: OVERLAY + 0x20,
                bss_end: OVERLAY,
            }],
        )
        .is_err());
    }

    #[test]
    fn a_moved_recipe_cannot_override_the_dense_pack() {
        let (rom, pack, recipes) = fixture();
        for (load_start, label) in [
            (BOOT, "at the resident start"),
            (BOOT + 0x2000, "at the resident end"),
        ] {
            let mut moved = recipes.clone();
            for recipe in &mut moved {
                recipe.load_start = load_start;
            }
            assert_eq!(
                build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &moved),
                Err(GenerationTopologyError::OverlayRecipeMismatch { index: 0 }),
                "a split {label} must not compose"
            );
        }
    }

    #[test]
    fn resident_split_refuses_physical_overlap_through_a_different_kseg_alias() {
        let alias = BOOT + 0x2000_0000;
        let (rom, pack, recipes) = fixture_with_overlays(&[DenseAotGenerationInput {
            name: "overlay_alias",
            source_rom_start: 0x3000,
            source_rom_end: 0x3010,
            load_start: alias,
            text_start: alias,
            text_end: alias + 0x10,
            data_start: alias + 0x10,
            data_end: alias + 0x10,
            bss_start: alias + 0x10,
            bss_end: alias + 0x10,
        }]);
        assert_eq!(
            build_generation_topology_v1(&rom, &pack, "boot", RESIDENT_ID_DOMAIN, &recipes),
            Err(GenerationTopologyError::ResidentAliasConflict { index: 0 }),
        );
    }

    #[test]
    fn state_space_preserves_only_noninvalidated_generation_segments() {
        let (rom, pack, recipes) = fixture();
        let analysis = build_generation_geometry_analysis_v1(
            &rom,
            &pack,
            "boot",
            RESIDENT_ID_DOMAIN,
            &recipes,
            GenerationGeometryStateSpaceLimits::default(),
        )
        .unwrap();
        assert!(analysis.pcs_may_coexist_by_geometry_v1("boot", BOOT + 4, "overlay_a", OVERLAY,));
        assert!(!analysis.pcs_may_coexist_by_geometry_v1(
            "boot",
            OVERLAY + 4,
            "overlay_a",
            OVERLAY,
        ));
        assert!(analysis.pcs_may_coexist_by_geometry_v1(
            "overlay_a",
            OVERLAY + 4,
            "overlay_b",
            OVERLAY + 0x44,
        ));
    }

    #[test]
    fn state_enumeration_is_bounded() {
        let (rom, pack, recipes) = fixture();
        assert!(matches!(
            build_generation_geometry_analysis_v1(
                &rom,
                &pack,
                "boot",
                RESIDENT_ID_DOMAIN,
                &recipes,
                GenerationGeometryStateSpaceLimits { max_states: 1 },
            ),
            Err(GenerationTopologyError::StateLimitExceeded { limit: 1, .. })
        ));
    }

    #[test]
    fn exact_physical_conflict_selects_one_catalog_generation() {
        let (rom, pack, topology, catalog, digest, request) = transfer_fixture(0);
        let resolution = verify_catalog_bound_exact_transfer_v1(
            &rom, &pack, &topology, &catalog, digest, request,
        )
        .unwrap();
        let CatalogBoundExactTransferResolutionV1::Authorized(capability) = resolution else {
            panic!("one nonconflicting generation must be selected");
        };
        assert_eq!(capability.target_bank(), "overlay_a");
    }

    #[test]
    fn exact_physical_conflicts_yield_typed_activation_miss() {
        let (rom, pack, topology, catalog, digest, request) =
            transfer_fixture_with_conflicts(0, true, true, ExactTransferKindV1::Call);
        assert!(matches!(
            verify_catalog_bound_exact_transfer_v1(
                &rom, &pack, &topology, &catalog, digest, request,
            )
            .unwrap(),
            CatalogBoundExactTransferResolutionV1::ActivationMiss {
                excluded_generations,
                ..
            } if excluded_generations.len() == 2
        ));
    }

    #[test]
    fn absent_physical_conflicts_remain_typed_ambiguous() {
        let (rom, pack, topology, catalog, digest, request) =
            transfer_fixture_with_conflicts(0, false, false, ExactTransferKindV1::Call);
        assert!(matches!(
            verify_catalog_bound_exact_transfer_v1(
                &rom, &pack, &topology, &catalog, digest, request,
            )
            .unwrap(),
            CatalogBoundExactTransferResolutionV1::Ambiguous {
                compatible_generations,
                ..
            } if compatible_generations.len() == 2
        ));
    }

    #[test]
    fn exact_transfer_store_delay_cannot_mint_authority() {
        let (rom, pack, topology, catalog, digest, request) = transfer_fixture(0xa400_0000);
        let delay_pc = request.source_pc + 4;
        assert!(matches!(
            verify_catalog_bound_exact_transfer_v1(
                &rom, &pack, &topology, &catalog, digest, request,
            ),
            Err(CatalogBoundExactTransferErrorV1::ControlOrDelayMayWriteMemory {
                pc
            })
            if pc == delay_pc
        ));
    }

    #[test]
    fn catalog_definition_digest_is_bound_and_observations_are_not_authority() {
        let (rom, pack, topology, mut catalog, digest, request) = transfer_fixture(0);
        catalog
            .active_segments
            .push(fn64_cpu_runtime::ActiveGenerationSegment {
                start: GuestPc::new(OVERLAY),
                end: GuestPc::new(OVERLAY + 4),
                generation: catalog.generations[0].generation,
            });
        assert!(matches!(
            verify_catalog_bound_exact_transfer_v1(
                &rom,
                &pack,
                &topology,
                &catalog,
                digest,
                request.clone(),
            ),
            Ok(CatalogBoundExactTransferResolutionV1::Authorized(_))
        ));
        assert!(matches!(
            verify_catalog_bound_exact_transfer_v1(
                &rom,
                &pack,
                &topology,
                &catalog,
                {
                    let mut wrong = digest;
                    wrong[0] ^= 1;
                    wrong
                },
                request,
            ),
            Err(CatalogBoundExactTransferErrorV1::CatalogDefinitionDigestMismatch)
        ));
    }

    #[test]
    fn snapshot_composer_consumes_only_selected_call_capability() {
        let (rom, pack, topology, catalog, digest, request) = transfer_fixture(0);
        let source_pc = request.source_pc;
        let target_pc = request.target_pc;
        let resolution = verify_catalog_bound_exact_transfer_v1(
            &rom, &pack, &topology, &catalog, digest, request,
        )
        .unwrap();
        let CatalogBoundExactTransferResolutionV1::Authorized(mut capability) = resolution else {
            panic!("fixture must select overlay_a");
        };
        let boot = &rom.bytes[0x1000..0x2400];
        let overlay_a = &rom.bytes[0x3000..0x3800];
        let overlay_b = &rom.bytes[0x3800..0x4000];
        let mut facts = FactDb::new();
        prove_transfer_bank(
            &mut facts,
            "boot",
            0x1000,
            BOOT,
            boot.len() as u32,
            Some(source_pc),
        );
        prove_transfer_bank(
            &mut facts,
            "overlay_a",
            0x3000,
            OVERLAY,
            overlay_a.len() as u32,
            None,
        );
        prove_transfer_bank(
            &mut facts,
            "overlay_b",
            0x3800,
            OVERLAY,
            overlay_b.len() as u32,
            None,
        );
        let inputs = [
            MaterializedBankInput {
                bank: "boot",
                va_start: BOOT,
                bytes: boot,
                seed_roots: &[source_pc],
            },
            MaterializedBankInput {
                bank: "overlay_a",
                va_start: OVERLAY,
                bytes: overlay_a,
                seed_roots: &[target_pc],
            },
            MaterializedBankInput {
                bank: "overlay_b",
                va_start: OVERLAY,
                bytes: overlay_b,
                seed_roots: &[target_pc],
            },
        ];
        let without =
            crate::snapshot::compose_materialized_banks_v1(&rom, &facts, &inputs).unwrap();
        assert!(without[1..].iter().all(|snapshot| !snapshot.banks[0]
            .authority_closure
            .cfg
            .proven_roots
            .contains(&target_pc)));

        let with = compose_materialized_banks_catalog_bound_v1(
            &rom,
            &facts,
            &inputs,
            &pack,
            &topology,
            digest,
            std::slice::from_ref(&capability),
        )
        .unwrap()
        .into_diagnostic_snapshots();
        assert!(with[1].banks[0]
            .authority_closure
            .cfg
            .proven_roots
            .contains(&target_pc));
        assert!(!with[2].banks[0]
            .authority_closure
            .cfg
            .proven_roots
            .contains(&target_pc));
        assert!(with[1].facts.facts().iter().any(|fact| matches!(
            fact,
            Fact::DirectCall { source, target }
                if source.bank == "boot"
                    && source.pc == source_pc
                    && target.bank == "overlay_a"
                    && target.pc == target_pc
        )));

        let recipes = pack
            .generations
            .iter()
            .skip(1)
            .enumerate()
            .map(|(index, generation)| OverlayLoadRecipeV1 {
                schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
                descriptor_rom_offset: 0x200 + index as u32 * 0x24,
                rom_start: generation.source_rom_start,
                rom_end: generation.source_rom_end,
                load_start: generation.load_start,
                text_start: generation.text_start,
                text_end: generation.text_end,
                data_start: generation.data_start,
                data_end: generation.data_end,
                bss_start: generation.bss_start,
                bss_end: generation.bss_end,
                loaded_sha256: generation.loaded_sha256.clone(),
                text_sha256: generation.loaded_sha256.clone(),
            })
            .collect::<Vec<_>>();
        let other_topology = build_generation_topology_v1(
            &rom,
            &pack,
            "boot",
            b"fn64:test-other-resident-domain:v1:",
            &recipes,
        )
        .unwrap();
        assert_eq!(
            compose_materialized_banks_catalog_bound_v1(
                &rom,
                &facts,
                &inputs,
                &pack,
                &other_topology,
                digest,
                std::slice::from_ref(&capability),
            )
            .unwrap_err(),
            crate::snapshot::SnapshotError::CatalogCapabilityIdentityMismatch { index: 0 }
        );
        let mut other_catalog_digest = digest;
        other_catalog_digest[0] ^= 1;
        assert_eq!(
            compose_materialized_banks_catalog_bound_v1(
                &rom,
                &facts,
                &inputs,
                &pack,
                &topology,
                other_catalog_digest,
                std::slice::from_ref(&capability),
            )
            .unwrap_err(),
            crate::snapshot::SnapshotError::CatalogCapabilityIdentityMismatch { index: 0 }
        );
        capability.target_generation ^= 1;
        assert_eq!(
            compose_materialized_banks_catalog_bound_v1(
                &rom,
                &facts,
                &inputs,
                &pack,
                &topology,
                digest,
                &[capability],
            )
            .unwrap_err(),
            crate::snapshot::SnapshotError::CatalogCapabilityIdentityMismatch { index: 0 }
        );
    }

    #[test]
    fn selected_direct_jump_grants_reachability_without_callable_authority() {
        let (rom, pack, topology, catalog, digest, request) =
            transfer_fixture_with_conflicts(0, false, true, ExactTransferKindV1::Jump);
        let source_pc = request.source_pc;
        let target_pc = request.target_pc;
        let CatalogBoundExactTransferResolutionV1::Authorized(capability) =
            verify_catalog_bound_exact_transfer_v1(
                &rom, &pack, &topology, &catalog, digest, request,
            )
            .unwrap()
        else {
            panic!("jump fixture must select overlay_a");
        };
        let boot = &rom.bytes[0x1000..0x2400];
        let overlay_a = &rom.bytes[0x3000..0x3800];
        let overlay_b = &rom.bytes[0x3800..0x4000];
        let mut facts = FactDb::new();
        prove_transfer_bank(
            &mut facts,
            "boot",
            0x1000,
            BOOT,
            boot.len() as u32,
            Some(source_pc),
        );
        prove_transfer_bank(
            &mut facts,
            "overlay_a",
            0x3000,
            OVERLAY,
            overlay_a.len() as u32,
            None,
        );
        prove_transfer_bank(
            &mut facts,
            "overlay_b",
            0x3800,
            OVERLAY,
            overlay_b.len() as u32,
            None,
        );
        let inputs = [
            MaterializedBankInput {
                bank: "boot",
                va_start: BOOT,
                bytes: boot,
                seed_roots: &[source_pc],
            },
            MaterializedBankInput {
                bank: "overlay_a",
                va_start: OVERLAY,
                bytes: overlay_a,
                seed_roots: &[target_pc],
            },
            MaterializedBankInput {
                bank: "overlay_b",
                va_start: OVERLAY,
                bytes: overlay_b,
                seed_roots: &[target_pc],
            },
        ];
        let snapshots = compose_materialized_banks_catalog_bound_v1(
            &rom,
            &facts,
            &inputs,
            &pack,
            &topology,
            digest,
            &[capability],
        )
        .unwrap()
        .into_diagnostic_snapshots();
        assert!(snapshots[1].banks[0]
            .authority_closure
            .cfg
            .proven_roots
            .contains(&target_pc));
        assert!(!snapshots[1].facts.facts().iter().any(|fact| matches!(
            fact,
            Fact::DirectCall { source, target }
                if source.bank == "boot" && target.bank == "overlay_a"
        )));
        assert!(!snapshots[1].banks[0]
            .owner_proof
            .assessments
            .iter()
            .any(|assessment| matches!(
                assessment,
                crate::owner_proof::OwnerAssessment::Proven { owner }
                    if owner.entry.pc == target_pc
            )));
    }

    /// Read-only selected-ROM characterization. No ROM-derived bytes or
    /// generated game output enter the repository; the caller supplies their
    /// private image through the normal discovery environment variable.
    #[test]
    #[ignore = "requires private FN64_DISCOVER_NWXE_ROM"]
    fn wm_known_catalog_transfer_outcomes() {
        use crate::banks::{BankNamePattern, BOOT_BANK};
        use crate::delta_vote::DeltaVoteConfig;
        use crate::overlay_regions::SearchConfig;
        use crate::{run_discovery_with_recovered_overlay_regions, RecoveredOverlayInput};

        let path = std::env::var("FN64_DISCOVER_NWXE_ROM")
            .expect("FN64_DISCOVER_NWXE_ROM names the caller-owned NWXE ROM");
        let raw = std::fs::read(path).unwrap();
        let search = SearchConfig::aki_family();
        let input = RecoveredOverlayInput {
            min_mapped_regions: search.min_records,
            search,
            delta_vote: DeltaVoteConfig::default(),
            table_name: "recovered_overlay_descriptors".to_owned(),
            bank_name: BankNamePattern::new("recovered_overlay_", 0, ""),
        };
        let (rom, _facts, recovery) =
            run_discovery_with_recovered_overlay_regions(&raw, &input).unwrap();
        let recipes =
            crate::overlay_recipe::admitted_overlay_load_recipes_v1(&rom.bytes, &recovery).unwrap();
        let names = (0..recipes.len())
            .map(|index| format!("recovered_overlay_{index}"))
            .collect::<Vec<_>>();
        let mut inputs = vec![DenseAotGenerationInput {
            name: BOOT_BANK,
            source_rom_start: 0x1000,
            source_rom_end: 0x101000,
            load_start: 0x8000_0400,
            text_start: 0x8000_0400,
            text_end: 0x8010_0400,
            data_start: 0x8010_0400,
            data_end: 0x8010_0400,
            bss_start: 0x8010_0400,
            bss_end: 0x8010_0400,
        }];
        inputs.extend(
            names
                .iter()
                .zip(&recipes)
                .map(|(name, recipe)| DenseAotGenerationInput::from((name.as_str(), recipe))),
        );
        let dense = build_dense_aot_pack_v1(&rom, &inputs).unwrap();
        let topology = build_generation_topology_v1(
            &rom,
            &dense,
            BOOT_BANK,
            b"fn64:block-boot-resident-tail-generation:v1:",
            &recipes,
        )
        .unwrap();
        let mut generations = topology
            .generations
            .iter()
            .map(|generation| {
                let bytes = generation_bytes(&rom, &dense, &topology, &[], generation).unwrap();
                let generation_name = if generation.role == CatalogGenerationRoleV1::ResidentTail {
                    "resident_tail"
                } else {
                    generation.materialized_bank.as_str()
                };
                let shards = bytes
                    .chunks(crate::dense_aot_pack::DENSE_AOT_SHARD_BYTES as usize)
                    .enumerate()
                    .map(|(index, bytes)| {
                        let start = generation.image_start
                            + u32::try_from(
                                index * crate::dense_aot_pack::DENSE_AOT_SHARD_BYTES as usize,
                            )
                            .unwrap();
                        let words = bytes
                            .chunks_exact(4)
                            .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
                            .collect::<Vec<_>>();
                        PrecompiledShard::new(
                            BankId::new(crate::dense_aot_pack::dense_aot_artifact_bank_id(
                                &rom.sha256,
                                generation_name,
                                start,
                                &words,
                            )),
                            GuestPc::new(start),
                            GuestPc::new(start + bytes.len() as u32),
                        )
                        .unwrap()
                    })
                    .collect();
                PrecompiledGenerationEvidenceV1 {
                    generation: fn64_cpu_runtime::GenerationId::new(generation.generation_id),
                    image_start: GuestPc::new(generation.image_start),
                    image_end: GuestPc::new(generation.image_end),
                    invalidation_start: GuestPc::new(generation.invalidation_start),
                    invalidation_end: GuestPc::new(generation.invalidation_end),
                    expected_sha256: parse_sha256(&generation.image_sha256).unwrap(),
                    shards,
                }
            })
            .collect::<Vec<_>>();
        generations.sort_by_key(|generation| generation.generation.get());
        let mut backings = topology
            .generations
            .iter()
            .map(|generation| PrecompiledGenerationBackingEvidenceV1 {
                generation: fn64_cpu_runtime::GenerationId::new(generation.generation_id),
                spans: vec![BackedExecutableSpanV1::new(
                    GuestPc::new(generation.invalidation_start),
                    generation.invalidation_start & 0x1fff_ffff,
                    generation.invalidation_end - generation.invalidation_start,
                )
                .unwrap()],
            })
            .collect::<Vec<_>>();
        backings.sort_by_key(|backing| backing.generation.get());
        let catalog = BackedGenerationCatalogEvidenceV1 {
            schema: BACKED_GENERATION_CATALOG_EVIDENCE_SCHEMA_V1.to_owned(),
            generations,
            backings,
            active_segments: Vec::new(),
        };
        let digest = catalog_definition_sha256_v1(&catalog);
        let verify = |source_pc, kind, target_pc| {
            verify_catalog_bound_exact_transfer_v1(
                &rom,
                &dense,
                &topology,
                &catalog,
                digest,
                ExactTransferRequestV1 {
                    source_bank: BOOT_BANK.to_owned(),
                    source_pc,
                    kind,
                    target_pc,
                },
            )
        };
        let first = verify(0x800e_1bcc, ExactTransferKindV1::Call, 0x8013_b744).unwrap();
        assert!(matches!(
            first,
            CatalogBoundExactTransferResolutionV1::Authorized(ref capability)
                if capability.target_bank() == "recovered_overlay_2"
        ));
        assert!(matches!(
            verify(0x800f_1de4, ExactTransferKindV1::Jump, 0x8010_211c,).unwrap(),
            CatalogBoundExactTransferResolutionV1::ActivationMiss { .. }
        ));
        assert!(matches!(
            verify(0x800e_1bb4, ExactTransferKindV1::Call, 0x8013_c3c0,),
            Err(CatalogBoundExactTransferErrorV1::ControlOrDelayMayWriteMemory { pc: 0x800e_1bb8 })
        ));
    }

    #[test]
    fn boot_capture_generations_build_topology_catalog_and_enforce_live_runtime_dispatch() {
        use crate::banks::BOOT_BANK;
        use crate::boot_capture::{
            admit_boot_capture_receipt, run_deterministic_boot_capture, BootCaptureConfigV1,
        };
        use crate::runtime_generation_catalog::build_backed_dense_generation_catalog_with_boot_captures_v1;
        use fn64_cpu_runtime::{
            verify_precompiled_instruction_word, CodeOrigin, GenerationLookupError, GuestPc, Rdram,
            RDRAM_LEN,
        };

        // Synthetic ROM: boot writes Image A (returns 1) to 0x8020_0000 and calls
        // it, then overwrites 0x8020_0000 with Image B (returns 2) and calls it.
        const SLOT: u32 = 0x8020_0000;
        const SLOT_PHYS: u32 = 0x0020_0000;
        const BOOT_START: u32 = 0x8000_0400;
        let put_u32 = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        raw[0x20..0x24].copy_from_slice(b"GENT");
        let pi_load_and_call = |rom_off: u32| -> Vec<u32> {
            vec![
                0x3c08_a460,                       // lui $t0, 0xa460
                0x3c09_0020,                       // lui $t1, 0x0020 (dram)
                0xad09_0000,                       // sw  $t1, 0($t0)
                0x3c09_1000,                       // lui $t1, 0x1000 (cart)
                0x3529_0000 | (rom_off & 0xffff),  // ori $t1, $t1, rom_off
                0xad09_0004,                       // sw  $t1, 4($t0)
                0x2409_000b,                       // addiu $t1, $zero, 11 (12 bytes)
                0xad09_000c,                       // sw  $t1, 12($t0)
                0x0c08_0000,                       // jal 0x8020_0000
                0x0000_0000,                       // nop
            ]
        };
        let mut boot_words = Vec::new();
        boot_words.extend(pi_load_and_call(0x2000));
        boot_words.extend(pi_load_and_call(0x2100));
        boot_words.push(0x03e0_0008); // jr $ra
        boot_words.push(0x0000_0000); // nop
        for (i, word) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, *word);
        }
        // Image A at ROM 0x2000: addiu $v0, $zero, 1; jr $ra; nop
        for (i, word) in [0x2402_0001u32, 0x03e0_0008, 0x0000_0000].iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, *word);
        }
        // Image B at ROM 0x2100: addiu $v0, $zero, 2; jr $ra; nop
        for (i, word) in [0x2402_0002u32, 0x03e0_0008, 0x0000_0000].iter().enumerate() {
            put_u32(&mut raw, 0x2100 + i * 4, *word);
        }

        let rom = crate::normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        assert!(receipt.is_generational());
        assert_eq!(receipt.superseded_banks, 1);
        assert_eq!(receipt.banks.len(), 2);

        let mut facts = crate::FactDb::new();
        let boot_mapping = facts.insert(crate::Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: crate::RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x2000,
            va_start: BOOT_START,
            va_end: BOOT_START + 0x1000,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                crate::ProofState::Proven,
                vec![boot_mapping],
                "test_boot",
            )
            .unwrap();
        let admitted = admit_boot_capture_receipt(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admitted.len(), 2);

        let dense = build_dense_aot_pack_v1(
            &rom,
            &[DenseAotGenerationInput {
                name: BOOT_BANK,
                source_rom_start: 0x1000,
                source_rom_end: 0x2000,
                load_start: BOOT_START,
                text_start: BOOT_START,
                text_end: BOOT_START + 0x1000,
                data_start: BOOT_START + 0x1000,
                data_end: BOOT_START + 0x1000,
                bss_start: BOOT_START + 0x1000,
                bss_end: BOOT_START + 0x1000,
            }],
        )
        .unwrap();
        let topology = build_generation_topology_with_boot_captures_v1(
            &rom,
            &dense,
            BOOT_BANK,
            RESIDENT_ID_DOMAIN,
            &[],
            &receipt.banks,
        )
        .unwrap();
        assert_eq!(topology.generations.len(), 2);
        assert!(topology
            .generations
            .iter()
            .all(|g| g.role == CatalogGenerationRoleV1::BootCapture));

        let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom,
            &dense,
            &topology,
            &receipt.banks,
        )
        .unwrap();
        assert_eq!(catalog.generations().len(), 2);
        assert!(catalog
            .generations()
            .iter()
            .all(|g| g.origin() == CodeOrigin::BootCapture));

        // Validate exact-transfer context binds cleanly to the backed catalog.
        let _context = validate_catalog_bound_exact_transfer_context_with_boot_captures_v1(
            &rom,
            &dense,
            &topology,
            &catalog,
            &receipt.banks,
        )
        .unwrap();

        // Live dispatch lifecycle on Rdram:
        let mut storage = vec![0u8; RDRAM_LEN];
        let write_slot = |storage: &mut [u8], bytes: &[u8]| {
            for (i, &byte) in bytes.iter().enumerate() {
                storage[(SLOT_PHYS as usize + i) ^ 3] = byte;
            }
        };

        // 1. Unloaded (zeroed) slot: NoActiveGeneration before activation, fails closed on fetch.
        assert_eq!(
            catalog.resolve_active(GuestPc::new(SLOT)),
            Err(GenerationLookupError::NoActiveGeneration {
                pc: GuestPc::new(SLOT),
            })
        );
        {
            let mem = Rdram::new(&mut storage);
            assert!(matches!(
                catalog.activate_for_fetch(GuestPc::new(SLOT), &mem),
                Err(GenerationLookupError::NoGenerationMatched { .. })
            ));
        }

        // 2. Load Image A: activates g0 cleanly and passes live word verification.
        write_slot(&mut storage, &receipt.banks[0].bytes);
        let g0_entry = {
            let mem = Rdram::new(&mut storage);
            let resolved = catalog
                .activate_for_fetch(GuestPc::new(SLOT), &mem)
                .unwrap();
            assert_eq!(
                resolved.generation.get(),
                boot_capture_generation_id_v1(&rom.sha256, &receipt.banks[0])
            );
            assert_eq!(
                catalog.resolve_active(GuestPc::new(SLOT)),
                Ok(resolved.entry)
            );
            verify_precompiled_instruction_word(
                resolved.entry.bank,
                GuestPc::new(SLOT),
                0x2402_0001,
                &mem,
            )
            .unwrap();
            resolved.entry
        };

        // 3. Overwrite slot with Image B: live word check for stale g0 fails
        //    (detecting replacement before any stale instruction effect), physical
        //    invalidation retires g0 to NoActiveGeneration, and re-activation
        //    selects g1 with a distinct shard BankId.
        write_slot(&mut storage, &receipt.banks[1].bytes);
        {
            let mem = Rdram::new(&mut storage);
            let miss = verify_precompiled_instruction_word(
                g0_entry.bank,
                GuestPc::new(SLOT),
                0x2402_0001,
                &mem,
            )
            .expect_err("stale g0 word must be rejected when RDRAM holds Image B");
            assert_eq!(miss.expected_bank, g0_entry.bank);
            assert_eq!(miss.va_start, GuestPc::new(SLOT));
        }
        let retired = catalog
            .invalidate_physical_write(SLOT_PHYS, SLOT_PHYS + 12)
            .unwrap();
        assert_eq!(retired.len(), 1);
        assert_eq!(
            catalog.resolve_active(GuestPc::new(SLOT)),
            Err(GenerationLookupError::NoActiveGeneration {
                pc: GuestPc::new(SLOT),
            })
        );
        let g1_entry = {
            let mem = Rdram::new(&mut storage);
            let resolved = catalog
                .activate_for_fetch(GuestPc::new(SLOT), &mem)
                .unwrap();
            assert_eq!(
                resolved.generation.get(),
                boot_capture_generation_id_v1(&rom.sha256, &receipt.banks[1])
            );
            assert_ne!(resolved.entry.bank, g0_entry.bank);
            verify_precompiled_instruction_word(
                resolved.entry.bank,
                GuestPc::new(SLOT),
                0x2402_0002,
                &mem,
            )
            .unwrap();
            resolved.entry
        };
        assert_ne!(g0_entry.bank, g1_entry.bank);

        // 4. Clearing the slot retires g1 and refuses unrecognized bytes.
        write_slot(&mut storage, &[0u8; 12]);
        catalog
            .invalidate_physical_write(SLOT_PHYS, SLOT_PHYS + 12)
            .unwrap();
        assert_eq!(
            catalog.resolve_active(GuestPc::new(SLOT)),
            Err(GenerationLookupError::NoActiveGeneration {
                pc: GuestPc::new(SLOT),
            })
        );
        {
            let mem = Rdram::new(&mut storage);
            assert!(matches!(
                catalog.activate_for_fetch(GuestPc::new(SLOT), &mem),
                Err(GenerationLookupError::NoGenerationMatched { .. })
            ));
        }
    }

    #[test]
    fn boot_capture_generations_resolve_conflicting_cross_gen_call_and_refuse_unsound_inputs() {
        use crate::banks::BOOT_BANK;
        use crate::boot_capture::BootCaptureBankV1;
        use crate::runtime_generation_catalog::{
            build_backed_dense_generation_catalog_with_boot_captures_v1,
            RuntimeGenerationCatalogError,
        };
        use fn64_cpu_runtime::{BackedGenerationCatalogErrorV1, GenerationCatalogError};

        let mut raw = vec![0u8; 0x3000];
        raw[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        raw[8..12].copy_from_slice(&BOOT.to_be_bytes());
        let rom = crate::normalize(&raw).unwrap();
        let dense = build_dense_aot_pack_v1(
            &rom,
            &[DenseAotGenerationInput {
                name: BOOT_BANK,
                source_rom_start: 0x1000,
                source_rom_end: 0x2000,
                load_start: BOOT,
                text_start: BOOT,
                text_end: BOOT + 0x1000,
                data_start: BOOT + 0x1000,
                data_end: BOOT + 0x1000,
                bss_start: BOOT + 0x1000,
                bss_end: BOOT + 0x1000,
            }],
        )
        .unwrap();

        let mk_bank =
            |name: &str, va_start: u32, physical_start: u32, words: &[u32], generation: u32| {
                let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
                let va_end = va_start + bytes.len() as u32;
                BootCaptureBankV1 {
                    bank: name.to_owned(),
                    va_start,
                    va_end,
                    physical_start,
                    bytes_sha256: format!("{:x}", Sha256::digest(&bytes)),
                    bytes,
                    seed_roots: vec![va_start],
                    generation,
                }
            };

        const SRC: u32 = 0x8020_0000;
        const TGT: u32 = 0x8021_0000;
        let jal_tgt = 0x0c00_0000 | ((TGT >> 2) & 0x03ff_ffff);

        // Source bank S at 0x8020_0000 calls TGT = 0x8021_0000.
        // Target T_compat at 0x8021_0000 (phys disjoint from S) can coexist with S.
        // Target T_conflict spans [0x8020_0000, 0x8021_000c) with conflicting bytes
        // at 0x0020_0000, so it cannot coexist with S.
        let src = mk_bank("boot_capture_80200000", SRC, 0x0020_0000, &[jal_tgt, 0, 0x03e0_0008, 0], 0);
        let tgt_compat = mk_bank(
            "boot_capture_80210000",
            TGT,
            0x0021_0000,
            &[0x2402_0001, 0x03e0_0008, 0],
            0,
        );
        let mut conflict_words = vec![0x2402_0099u32; ((TGT - SRC) / 4) as usize];
        conflict_words.extend([0x2402_0002, 0x03e0_0008, 0]);
        let tgt_conflict = mk_bank("boot_capture_80200000_g1", SRC, 0x0020_0000, &conflict_words, 1);

        let captured = vec![src.clone(), tgt_compat.clone(), tgt_conflict];
        let topology = build_generation_topology_with_boot_captures_v1(
            &rom,
            &dense,
            BOOT_BANK,
            RESIDENT_ID_DOMAIN,
            &[],
            &captured,
        )
        .unwrap();
        let catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom, &dense, &topology, &captured,
        )
        .unwrap();
        let context = validate_catalog_bound_exact_transfer_context_with_boot_captures_v1(
            &rom, &dense, &topology, &catalog, &captured,
        )
        .unwrap();
        let resolved = context
            .verify(ExactTransferRequestV1 {
                source_bank: src.bank.clone(),
                source_pc: SRC,
                kind: ExactTransferKindV1::Call,
                target_pc: TGT,
            })
            .unwrap();
        assert!(matches!(
            resolved,
            CatalogBoundExactTransferResolutionV1::Authorized(ref cap)
                if cap.target_bank() == tgt_compat.bank
        ));

        // Ambiguous: two targets BOTH physically disjoint from S must return Ambiguous.
        let tgt_other = mk_bank(
            "boot_capture_80210000_g1",
            TGT,
            0x0021_0000,
            &[0x2402_0003, 0x03e0_0008, 0],
            1,
        );
        let ambig_captured = vec![src.clone(), tgt_compat.clone(), tgt_other];
        let ambig_topo = build_generation_topology_with_boot_captures_v1(
            &rom,
            &dense,
            BOOT_BANK,
            RESIDENT_ID_DOMAIN,
            &[],
            &ambig_captured,
        )
        .unwrap();
        let ambig_cat = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom,
            &dense,
            &ambig_topo,
            &ambig_captured,
        )
        .unwrap();
        let ambig_ctx = validate_catalog_bound_exact_transfer_context_with_boot_captures_v1(
            &rom,
            &dense,
            &ambig_topo,
            &ambig_cat,
            &ambig_captured,
        )
        .unwrap();
        assert!(matches!(
            ambig_ctx
                .verify(ExactTransferRequestV1 {
                    source_bank: src.bank.clone(),
                    source_pc: SRC,
                    kind: ExactTransferKindV1::Call,
                    target_pc: TGT,
                })
                .unwrap(),
            CatalogBoundExactTransferResolutionV1::Ambiguous {
                compatible_generations,
                ..
            } if compatible_generations.len() == 2
        ));

        // Negative 1: aliasing resident boot physical memory fails ResidentAliasConflict.
        let boot_alias = mk_bank(
            "boot_capture_00200400",
            0x0020_0400,
            BOOT & 0x1fff_ffff,
            &[0x03e0_0008, 0],
            0,
        );
        assert!(matches!(
            build_generation_topology_with_boot_captures_v1(
                &rom,
                &dense,
                BOOT_BANK,
                RESIDENT_ID_DOMAIN,
                &[],
                &[boot_alias],
            ),
            Err(GenerationTopologyError::ResidentAliasConflict { .. })
        ));

        // Negative 2: identical image bytes at the same VA fails AmbiguousImageIdentity.
        let dup_a = mk_bank("boot_capture_80200000", SRC, 0x0020_0000, &[0x03e0_0008, 0], 0);
        let dup_b = mk_bank("boot_capture_80200000_g1", SRC, 0x0020_0000, &[0x03e0_0008, 0], 1);
        let dup_topo = build_generation_topology_with_boot_captures_v1(
            &rom,
            &dense,
            BOOT_BANK,
            RESIDENT_ID_DOMAIN,
            &[],
            &[dup_a.clone(), dup_b.clone()],
        )
        .unwrap();
        assert!(matches!(
            build_backed_dense_generation_catalog_with_boot_captures_v1(
                &rom,
                &dense,
                &dup_topo,
                &[dup_a, dup_b],
            ),
            Err(RuntimeGenerationCatalogError::RegisteringGeneration {
                error: GenerationCatalogError::AmbiguousImageIdentity { .. },
                ..
            })
        ));

        // Negative 3: inconsistent overlapping VA->PA mappings fail InconsistentOverlappingMappings.
        let map_a = mk_bank("boot_capture_00300000", 0x0030_0000, 0x0030_0000, &[0x2402_0001, 0x03e0_0008], 0);
        let map_b = mk_bank("boot_capture_00300000_g1", 0x0030_0000, 0x0031_0000, &[0x2402_0002, 0x03e0_0008], 1);
        let map_topo = build_generation_topology_with_boot_captures_v1(
            &rom,
            &dense,
            BOOT_BANK,
            RESIDENT_ID_DOMAIN,
            &[],
            &[map_a.clone(), map_b.clone()],
        )
        .unwrap();
        assert!(matches!(
            build_backed_dense_generation_catalog_with_boot_captures_v1(
                &rom,
                &dense,
                &map_topo,
                &[map_a, map_b],
            ),
            Err(RuntimeGenerationCatalogError::ClosingCatalog(
                BackedGenerationCatalogErrorV1::InconsistentOverlappingMappings { .. }
            ))
        ));

        // Negative 4: tampered digest fails InvalidDigest.
        let mut bad_digest = src;
        bad_digest.bytes_sha256 = "0".repeat(64);
        assert_eq!(
            build_generation_topology_with_boot_captures_v1(
                &rom,
                &dense,
                BOOT_BANK,
                RESIDENT_ID_DOMAIN,
                &[],
                &[bad_digest],
            ),
            Err(GenerationTopologyError::InvalidDigest {
                field: "boot_capture"
            })
        );
    }
