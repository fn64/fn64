    use super::*;
    use crate::{
        BlockRun, CodeBank, CodeSpan, GeneratedBankRunner, InstructionBudget, RecompContext,
    };

    thread_local! {
        static BACKED_ACTIVATIONS: std::cell::RefCell<
            Vec<BackedGenerationActivationObservationV1>,
        > = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record_backed_activation(observation: &BackedGenerationActivationObservationV1) {
        BACKED_ACTIVATIONS.with(|observations| observations.borrow_mut().push(observation.clone()));
    }

    const VA: GuestPc = GuestPc::new(0x8000_0100);

    fn generation(id: u64, bank: u64, bytes: &[u8]) -> PrecompiledGeneration {
        PrecompiledGeneration::new(
            GenerationId::new(id),
            VA,
            GuestPc::new(VA.get() + bytes.len() as u32),
            VA,
            GuestPc::new(VA.get() + bytes.len() as u32),
            Sha256::digest(bytes).into(),
            vec![PrecompiledShard::new(
                BankId::new(bank),
                VA,
                GuestPc::new(VA.get() + bytes.len() as u32),
            )
            .unwrap()],
        )
        .unwrap()
    }

    fn write_image_at(mem: &mut Rdram<'_>, start: GuestPc, bytes: &[u8]) {
        for (index, word) in bytes.chunks_exact(4).enumerate() {
            mem.store_w(
                0xffff_ffff_0000_0000 | (u64::from(start.get()) + index as u64 * 4),
                u32::from_be_bytes(word.try_into().unwrap()),
            );
        }
    }

    fn unreachable_runner(
        _entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        unreachable!("catalog validation never enters a runner")
    }

    fn program_with_bank(bank: CodeBank) -> BlockProgram {
        let id = bank.id();
        let mut program = BlockProgram::new();
        program
            .register(bank, GeneratedBankRunner::new(id, unreachable_runner))
            .unwrap();
        program
    }

    fn write_physical_bytes(storage: &mut [u8], physical_start: u32, bytes: &[u8]) {
        for (index, byte) in bytes.iter().copied().enumerate() {
            let physical = usize::try_from(physical_start).unwrap() + index;
            storage[physical ^ 3] = byte;
        }
    }

    fn generation_at(id: u64, bank: u64, start: GuestPc, bytes: &[u8]) -> PrecompiledGeneration {
        let end = GuestPc::new(start.get() + u32::try_from(bytes.len()).unwrap());
        PrecompiledGeneration::new(
            GenerationId::new(id),
            start,
            end,
            start,
            end,
            Sha256::digest(bytes).into(),
            vec![PrecompiledShard::new(BankId::new(bank), start, end).unwrap()],
        )
        .unwrap()
    }

    fn backed_definition(
        generation: PrecompiledGeneration,
        backing: PrecompiledGenerationBackingV1,
    ) -> BackedPrecompiledGenerationCatalogV1 {
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(generation).unwrap();
        BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing]).unwrap()
    }

    #[test]
    fn activation_observer_reports_only_successful_physically_backed_selection() {
        let image_a = [0x24, 0x02, 0x00, 0x01];
        let image_b = [0x24, 0x02, 0x00, 0x02];
        let digest_a: [u8; 32] = Sha256::digest(image_a).into();
        let digest_b: [u8; 32] = Sha256::digest(image_b).into();
        BACKED_ACTIVATIONS.with(|observations| observations.borrow_mut().clear());
        let original = set_backed_generation_activation_observer_v1(None);
        assert!(
            set_backed_generation_activation_observer_v1(Some(record_backed_activation)).is_none()
        );

        let mut unbacked = PrecompiledGenerationCatalog::new();
        unbacked.register(generation(1, 11, &image_a)).unwrap();
        let mut virtual_storage = vec![0u8; 0x200];
        let mut virtual_mem = Rdram::new(&mut virtual_storage);
        write_image_at(&mut virtual_mem, VA, &image_a);
        unbacked.activate_for_fetch(VA, &virtual_mem).unwrap();

        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(generation(1, 11, &image_a)).unwrap();
        catalog.register(generation(2, 12, &image_b)).unwrap();
        let backing = |id| {
            PrecompiledGenerationBackingV1::new(
                GenerationId::new(id),
                vec![BackedExecutableSpanV1::new(VA, 0x100, 4).unwrap()],
            )
            .unwrap()
        };
        let mut backed =
            BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing(1), backing(2)])
                .unwrap();
        let mut storage = vec![0u8; 0x200];
        write_physical_bytes(&mut storage, 0x100, &image_a);
        backed
            .activate_for_fetch(VA, &Rdram::new(&mut storage))
            .unwrap();
        backed
            .activate_for_fetch(VA, &Rdram::new(&mut storage))
            .unwrap();
        assert!(matches!(
            backed.activate_for_fetch(GuestPc::new(VA.get() + 0x100), &Rdram::new(&mut storage)),
            Err(GenerationLookupError::UnmappedPc { .. })
        ));
        write_physical_bytes(&mut storage, 0x100, &image_b);
        backed
            .activate_for_fetch(VA, &Rdram::new(&mut storage))
            .unwrap();
        write_physical_bytes(&mut storage, 0x100, &[0xff; 4]);
        // Two generations contain VA and the corrupted bytes match neither, so
        // this is the "none of the candidates matched" case rather than "this
        // one image changed". Reporting only the first miss is what made
        // a three-candidate activation read as a single-generation
        // failure.
        assert!(matches!(
            backed.activate_for_fetch(VA, &Rdram::new(&mut storage)),
            Err(GenerationLookupError::NoGenerationMatched { candidates: 2, .. })
        ));

        let image_long = [
            image_a[0], image_a[1], image_a[2], image_a[3], 0x24, 0x03, 0x00, 0x03,
        ];
        let mut ambiguous_catalog = PrecompiledGenerationCatalog::new();
        ambiguous_catalog
            .register(generation(4, 14, &image_long))
            .unwrap();
        ambiguous_catalog
            .register(generation(5, 15, &image_a))
            .unwrap();
        let mut ambiguous = BackedPrecompiledGenerationCatalogV1::new(
            ambiguous_catalog,
            vec![
                PrecompiledGenerationBackingV1::new(
                    GenerationId::new(4),
                    vec![BackedExecutableSpanV1::new(VA, 0x100, 8).unwrap()],
                )
                .unwrap(),
                PrecompiledGenerationBackingV1::new(
                    GenerationId::new(5),
                    vec![BackedExecutableSpanV1::new(VA, 0x100, 4).unwrap()],
                )
                .unwrap(),
            ],
        )
        .unwrap();
        write_physical_bytes(&mut storage, 0x100, &image_long);
        assert!(matches!(
            ambiguous.activate_for_fetch(VA, &Rdram::new(&mut storage)),
            Err(GenerationLookupError::AmbiguousLiveImage { .. })
        ));
        assert!(ambiguous.active_segments().is_empty());

        assert!(set_backed_generation_activation_observer_v1(None).is_some());
        set_backed_generation_activation_observer_v1(original);

        BACKED_ACTIVATIONS.with(|observations| {
            assert_eq!(
                *observations.borrow(),
                vec![
                    BackedGenerationActivationObservationV1 {
                        requested_pc: VA,
                        generation: GenerationId::new(1),
                        entry: ExecutionKey::new(BankId::new(11), VA),
                        matched_image_sha256: digest_a,
                        newly_activated: true,
                        retired: Vec::new(),
                    },
                    BackedGenerationActivationObservationV1 {
                        requested_pc: VA,
                        generation: GenerationId::new(1),
                        entry: ExecutionKey::new(BankId::new(11), VA),
                        matched_image_sha256: digest_a,
                        newly_activated: false,
                        retired: vec![GenerationId::new(1)],
                    },
                    BackedGenerationActivationObservationV1 {
                        requested_pc: VA,
                        generation: GenerationId::new(2),
                        entry: ExecutionKey::new(BankId::new(12), VA),
                        matched_image_sha256: digest_b,
                        newly_activated: true,
                        retired: vec![GenerationId::new(1)],
                    },
                ]
            );
        });
    }

    #[test]
    fn initial_generation_images_accept_zero_or_one_exact_alternative() {
        let first = [0x24, 0x02, 0x00, 0x01];
        let second = [0x24, 0x03, 0x00, 0x02];
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(generation(1, 11, &first)).unwrap();
        catalog.register(generation(2, 12, &second)).unwrap();
        let backed = BackedPrecompiledGenerationCatalogV1::new(
            catalog,
            [1, 2]
                .into_iter()
                .map(|id| {
                    PrecompiledGenerationBackingV1::new(
                        GenerationId::new(id),
                        vec![BackedExecutableSpanV1::new(VA, 0x100, 4).unwrap()],
                    )
                    .unwrap()
                })
                .collect(),
        )
        .unwrap();

        let mut storage = vec![0u8; 0x200];
        {
            let mem = Rdram::new(&mut storage);
            assert!(backed
                .validate_initial_physical_images(|physical| mem.load_physical_bu(physical))
                .unwrap()
                .is_empty());
        }

        write_physical_bytes(&mut storage, 0x100, &first);
        {
            let mem = Rdram::new(&mut storage);
            assert_eq!(
                backed
                    .validate_initial_physical_images(|physical| mem.load_physical_bu(physical))
                    .unwrap(),
                [GenerationId::new(1)]
            );
        }

        write_physical_bytes(&mut storage, 0x100, &[0xff, 0xee, 0xdd, 0xcc]);
        let mem = Rdram::new(&mut storage);
        assert!(matches!(
            backed.validate_initial_physical_images(|physical| mem.load_physical_bu(physical)),
            Err(InitialGenerationImageErrorV1::UnrecognizedNonzeroByte {
                physical_address: 0x100,
                actual: 0xff,
            })
        ));
    }

    #[test]
    fn backed_catalog_definition_sha256_is_canonical_and_excludes_activation_state() {
        let first_start = GuestPc::new(0x8000_0100);
        let second_start = GuestPc::new(0x8000_0300);
        let first_bytes = [0x24, 0x02, 0x00, 0x01, 0x24, 0x03, 0x00, 0x02];
        let second_bytes = [0x24, 0x04, 0x00, 0x03, 0x24, 0x05, 0x00, 0x04];
        let make = |reverse: bool| {
            let generations = [
                generation_at(1, 11, first_start, &first_bytes),
                generation_at(2, 12, second_start, &second_bytes),
            ];
            let backing = |id: u64, start: GuestPc, first_physical: u32, second_physical: u32| {
                PrecompiledGenerationBackingV1::new(
                    GenerationId::new(id),
                    vec![
                        BackedExecutableSpanV1::new(
                            GuestPc::new(start.get() + 4),
                            second_physical,
                            4,
                        )
                        .unwrap(),
                        BackedExecutableSpanV1::new(start, first_physical, 4).unwrap(),
                    ],
                )
                .unwrap()
            };
            let backings = [
                backing(1, first_start, 0x100, 0x104),
                backing(2, second_start, 0x300, 0x304),
            ];
            let mut catalog = PrecompiledGenerationCatalog::new();
            let order = if reverse { [1, 0] } else { [0, 1] };
            for index in order {
                catalog.register(generations[index].clone()).unwrap();
            }
            BackedPrecompiledGenerationCatalogV1::new(
                catalog,
                order
                    .into_iter()
                    .map(|index| backings[index].clone())
                    .collect(),
            )
            .unwrap()
        };

        let baseline = make(false);
        let expected = baseline.canonical_definition_sha256();
        assert_eq!(make(true).canonical_definition_sha256(), expected);

        let mut activated = make(false);
        let mut storage = vec![0u8; 0x500];
        write_physical_bytes(&mut storage, 0x100, &first_bytes[..4]);
        write_physical_bytes(&mut storage, 0x104, &first_bytes[4..]);
        activated
            .activate_for_fetch(first_start, &Rdram::new(&mut storage))
            .unwrap();
        assert!(!activated.active_segments().is_empty());
        assert_eq!(activated.canonical_definition_sha256(), expected);
    }

    #[test]
    fn backed_catalog_definition_sha256_binds_generation_shards_and_backing_spans() {
        let image_start = GuestPc::new(VA.get() + 4);
        let image_end = GuestPc::new(VA.get() + 12);
        let invalidation_end = GuestPc::new(VA.get() + 16);
        let make = |id: u64,
                    image_start: GuestPc,
                    image_end: GuestPc,
                    invalidation_start: GuestPc,
                    invalidation_end: GuestPc,
                    expected_sha256: [u8; 32],
                    shards: Vec<PrecompiledShard>,
                    spans: Vec<BackedExecutableSpanV1>| {
            let generation = PrecompiledGeneration::new(
                GenerationId::new(id),
                image_start,
                image_end,
                invalidation_start,
                invalidation_end,
                expected_sha256,
                shards,
            )
            .unwrap();
            let backing =
                PrecompiledGenerationBackingV1::new(GenerationId::new(id), spans).unwrap();
            backed_definition(generation, backing).canonical_definition_sha256()
        };
        let shards = |bank: u64, start: GuestPc, end: GuestPc| {
            vec![PrecompiledShard::new(BankId::new(bank), start, end).unwrap()]
        };
        let spans = |start: GuestPc, physical: u32, len: u32| {
            vec![BackedExecutableSpanV1::new(start, physical, len).unwrap()]
        };
        let baseline = make(
            1,
            image_start,
            image_end,
            VA,
            invalidation_end,
            [0x11; 32],
            shards(11, image_start, image_end),
            spans(VA, 0x100, 16),
        );

        let variants = [
            make(
                2,
                image_start,
                image_end,
                VA,
                invalidation_end,
                [0x11; 32],
                shards(11, image_start, image_end),
                spans(VA, 0x100, 16),
            ),
            make(
                1,
                VA,
                image_end,
                VA,
                invalidation_end,
                [0x11; 32],
                shards(11, VA, image_end),
                spans(VA, 0x100, 16),
            ),
            make(
                1,
                image_start,
                invalidation_end,
                VA,
                invalidation_end,
                [0x11; 32],
                shards(11, image_start, invalidation_end),
                spans(VA, 0x100, 16),
            ),
            make(
                1,
                image_start,
                image_end,
                image_start,
                invalidation_end,
                [0x11; 32],
                shards(11, image_start, image_end),
                spans(image_start, 0x104, 12),
            ),
            make(
                1,
                image_start,
                image_end,
                VA,
                image_end,
                [0x11; 32],
                shards(11, image_start, image_end),
                spans(VA, 0x100, 12),
            ),
            make(
                1,
                image_start,
                image_end,
                VA,
                invalidation_end,
                [0x22; 32],
                shards(11, image_start, image_end),
                spans(VA, 0x100, 16),
            ),
            make(
                1,
                image_start,
                image_end,
                VA,
                invalidation_end,
                [0x11; 32],
                shards(12, image_start, image_end),
                spans(VA, 0x100, 16),
            ),
            make(
                1,
                image_start,
                image_end,
                VA,
                invalidation_end,
                [0x11; 32],
                vec![
                    PrecompiledShard::new(
                        BankId::new(11),
                        image_start,
                        GuestPc::new(image_start.get() + 4),
                    )
                    .unwrap(),
                    PrecompiledShard::new(
                        BankId::new(12),
                        GuestPc::new(image_start.get() + 4),
                        image_end,
                    )
                    .unwrap(),
                ],
                spans(VA, 0x100, 16),
            ),
            make(
                1,
                image_start,
                image_end,
                VA,
                invalidation_end,
                [0x11; 32],
                shards(11, image_start, image_end),
                spans(VA, 0x200, 16),
            ),
            make(
                1,
                image_start,
                image_end,
                VA,
                invalidation_end,
                [0x11; 32],
                shards(11, image_start, image_end),
                vec![
                    BackedExecutableSpanV1::new(VA, 0x100, 8).unwrap(),
                    BackedExecutableSpanV1::new(GuestPc::new(VA.get() + 8), 0x240, 8).unwrap(),
                ],
            ),
        ];
        assert!(variants.into_iter().all(|variant| variant != baseline));
    }

    #[test]
    fn backed_catalog_hashes_segmented_physical_pages_in_virtual_order() {
        // Two 4 KiB pages: 0x0040_1000 -> phys 0x1000 and 0x0040_2000 -> phys 0x3000.
        // The 8-byte image straddles the page boundary at 0x0040_1ffc..0x0040_2004.
        let start = GuestPc::new(0x0040_1ffc);
        let bytes = [0x24, 0x02, 0x00, 0x01, 0x24, 0x03, 0x00, 0x02];
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog
            .register(generation_at(1, 11, start, &bytes))
            .unwrap();
        let backing = PrecompiledGenerationBackingV1::new(
            GenerationId::new(1),
            vec![
                BackedExecutableSpanV1::new(start, 0x1ffc, 4).unwrap(),
                BackedExecutableSpanV1::new(GuestPc::new(start.get() + 4), 0x3000, 4).unwrap(),
            ],
        )
        .unwrap();
        let mut backed = BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing]).unwrap();
        let mut storage = vec![0u8; 0x4000];
        write_physical_bytes(&mut storage, 0x1ffc, &bytes[..4]);
        write_physical_bytes(&mut storage, 0x3000, &bytes[4..]);
        let mem = Rdram::new(&mut storage);

        // Context-free activation must refuse KUSEG TLB-mapped generations.
        assert!(matches!(
            backed.activate_for_fetch(start, &mem),
            Err(GenerationLookupError::AotMiss(_))
        ));

        let mut ctx = RecompContext::new();
        ctx.initialize_invalid_tlb_entries();
        let flags = 1 | (1 << 1) | (1 << 2) | (3 << 3); // G=1, V=1, D=1, C=3
        // Slot 0: VPN2=0x0040_0000 (pages 0x0040_0000 invalid, 0x0040_1000 -> phys 0x1000)
        ctx.write_cop0(0, 0);
        ctx.write_cop0(5, 0);
        ctx.write_cop0_64(10, 0x0040_0000);
        ctx.write_cop0(2, 1); // G=1, V=0
        ctx.write_cop0(3, (0x0000_1000 >> 6) | flags);
        ctx.tlbwi_record();
        // Slot 1: VPN2=0x0040_2000 (pages 0x0040_2000 -> phys 0x3000, 0x0040_3000 invalid)
        ctx.write_cop0(0, 1);
        ctx.write_cop0(5, 0);
        ctx.write_cop0_64(10, 0x0040_2000);
        ctx.write_cop0(2, (0x0000_3000 >> 6) | flags);
        ctx.write_cop0(3, 1); // G=1, V=0
        ctx.tlbwi_record();

        assert_eq!(
            backed
                .activate_for_fetch_with_tlb_context(start, &ctx, &mem)
                .unwrap()
                .entry,
            ExecutionKey::new(BankId::new(11), start)
        );
        assert_eq!(
            backed
                .resolve_active(GuestPc::new(start.get() + 4))
                .unwrap(),
            ExecutionKey::new(BankId::new(11), GuestPc::new(start.get() + 4))
        );
    }

    #[test]
    fn generation_backing_rejects_gaps_and_out_of_rdram_spans() {
        let gap = PrecompiledGenerationBackingV1::new(
            GenerationId::new(1),
            vec![
                BackedExecutableSpanV1::new(VA, 0x100, 4).unwrap(),
                BackedExecutableSpanV1::new(GuestPc::new(VA.get() + 8), 0x200, 4).unwrap(),
            ],
        );
        assert!(matches!(
            gap,
            Err(BackedGenerationCatalogErrorV1::BackingCoverageGap { .. })
        ));
        assert!(matches!(
            BackedExecutableSpanV1::new(VA, crate::runtime::RDRAM_LEN as u32 - 4, 8,),
            Err(BackedGenerationCatalogErrorV1::InvalidBackingSpan { .. })
        ));
    }

    #[test]
    fn backed_catalog_requires_one_exact_mapping_per_generation() {
        let bytes = [0x24, 0x02, 0x00, 0x01];
        let mut missing_catalog = PrecompiledGenerationCatalog::new();
        missing_catalog.register(generation(1, 11, &bytes)).unwrap();
        assert!(matches!(
            BackedPrecompiledGenerationCatalogV1::new(missing_catalog, Vec::new()),
            Err(BackedGenerationCatalogErrorV1::MissingGenerationBacking {
                generation
            }) if generation == GenerationId::new(1)
        ));

        let mut geometry_catalog = PrecompiledGenerationCatalog::new();
        geometry_catalog
            .register(generation(1, 11, &bytes))
            .unwrap();
        let short = PrecompiledGenerationBackingV1::new(
            GenerationId::new(1),
            vec![BackedExecutableSpanV1::new(VA, 0x100, 8).unwrap()],
        )
        .unwrap();
        assert!(matches!(
            BackedPrecompiledGenerationCatalogV1::new(geometry_catalog, vec![short]),
            Err(BackedGenerationCatalogErrorV1::BackingGeometryMismatch { .. })
        ));

        let empty_catalog = PrecompiledGenerationCatalog::new();
        let unknown = PrecompiledGenerationBackingV1::new(
            GenerationId::new(9),
            vec![BackedExecutableSpanV1::new(VA, 0x100, 4).unwrap()],
        )
        .unwrap();
        assert!(matches!(
            BackedPrecompiledGenerationCatalogV1::new(empty_catalog, vec![unknown]),
            Err(BackedGenerationCatalogErrorV1::UnknownGenerationBacking {
                generation
            }) if generation == GenerationId::new(9)
        ));
    }

    #[test]
    fn generation_validation_rejects_unclaimed_static_overlap_but_allows_adjacency() {
        let bytes = [0x24, 0x02, 0x00, 0x01];
        let make_backed = || {
            let mut catalog = PrecompiledGenerationCatalog::new();
            catalog.register(generation(1, 11, &bytes)).unwrap();
            BackedPrecompiledGenerationCatalogV1::new(
                catalog,
                vec![PrecompiledGenerationBackingV1::new(
                    GenerationId::new(1),
                    vec![BackedExecutableSpanV1::new(VA, 0x100, 4).unwrap()],
                )
                .unwrap()],
            )
            .unwrap()
        };
        let reserved = CodeBank::new(BankId::new(11), VA, vec![0x2402_0001]).unwrap();
        let mut overlapping = program_with_bank(reserved.clone());
        overlapping
            .register(
                CodeBank::new(BankId::new(12), VA, vec![0]).unwrap(),
                GeneratedBankRunner::new(BankId::new(12), unreachable_runner),
            )
            .unwrap();
        assert!(matches!(
            make_backed().validate_program(&overlapping),
            Err(GenerationCatalogError::StaticBankOverlapsGenerationOwnership {
                bank,
                generation,
                ..
            }) if bank == BankId::new(12) && generation == GenerationId::new(1)
        ));

        let mut adjacent = program_with_bank(reserved);
        adjacent
            .register(
                CodeBank::new(BankId::new(12), GuestPc::new(VA.get() + 4), vec![0]).unwrap(),
                GeneratedBankRunner::new(BankId::new(12), unreachable_runner),
            )
            .unwrap();
        assert_eq!(make_backed().validate_program(&adjacent), Ok(()));
    }

    #[test]
    fn overlapping_generation_alternatives_require_identical_backing_mapping() {
        let image_a = [0x24, 0x02, 0x00, 0x01];
        let image_b = [0x24, 0x02, 0x00, 0x02];
        let make_catalog = || {
            let mut catalog = PrecompiledGenerationCatalog::new();
            catalog.register(generation(1, 11, &image_a)).unwrap();
            catalog.register(generation(2, 12, &image_b)).unwrap();
            catalog
        };
        let backing = |generation, physical| {
            PrecompiledGenerationBackingV1::new(
                GenerationId::new(generation),
                vec![BackedExecutableSpanV1::new(VA, physical, 4).unwrap()],
            )
            .unwrap()
        };

        assert!(matches!(
            BackedPrecompiledGenerationCatalogV1::new(
                make_catalog(),
                vec![backing(1, 0x100), backing(2, 0x200)],
            ),
            Err(BackedGenerationCatalogErrorV1::InconsistentOverlappingMappings {
                first,
                second,
            }) if first == GenerationId::new(1) && second == GenerationId::new(2)
        ));
        assert!(BackedPrecompiledGenerationCatalogV1::new(
            make_catalog(),
            vec![backing(2, 0x100), backing(1, 0x100)],
        )
        .is_ok());
    }

    #[test]
    fn physical_write_retires_every_split_segment_of_the_affected_generation() {
        let resident_bytes = [
            0x24, 0x02, 0x00, 0x01, 0x24, 0x03, 0x00, 0x01, 0x24, 0x04, 0x00, 0x01, 0x24, 0x05,
            0x00, 0x01,
        ];
        let overlay_bytes = [0x24, 0x03, 0x00, 0x02, 0x24, 0x04, 0x00, 0x02];
        let overlay_start = GuestPc::new(VA.get() + 4);
        let overlay_end = GuestPc::new(VA.get() + 12);
        let resident = generation(1, 11, &resident_bytes);
        let overlay = PrecompiledGeneration::new(
            GenerationId::new(2),
            overlay_start,
            overlay_end,
            overlay_start,
            overlay_end,
            Sha256::digest(overlay_bytes).into(),
            vec![PrecompiledShard::new(BankId::new(12), overlay_start, overlay_end).unwrap()],
        )
        .unwrap();
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(resident).unwrap();
        catalog.register(overlay).unwrap();
        let resident_backing = PrecompiledGenerationBackingV1::new(
            GenerationId::new(1),
            vec![BackedExecutableSpanV1::new(VA, 0x100, 16).unwrap()],
        )
        .unwrap();
        let overlay_backing = PrecompiledGenerationBackingV1::new(
            GenerationId::new(2),
            vec![BackedExecutableSpanV1::new(overlay_start, 0x104, 8).unwrap()],
        )
        .unwrap();
        let mut backed = BackedPrecompiledGenerationCatalogV1::new(
            catalog,
            vec![resident_backing, overlay_backing],
        )
        .unwrap();
        let inactive_evidence = backed.evidence_snapshot();
        assert_eq!(
            inactive_evidence.schema,
            BACKED_GENERATION_CATALOG_EVIDENCE_SCHEMA_V1
        );
        assert!(inactive_evidence.active_segments.is_empty());
        assert_eq!(inactive_evidence.generations.len(), 2);
        assert_eq!(inactive_evidence.backings.len(), 2);
        assert_eq!(
            backed.physical_invalidation_ranges(),
            vec![PhysicalInvalidationRangeV1 {
                physical_start: 0x100,
                physical_end: 0x110,
            }]
        );
        let mut storage = vec![0u8; 0x200];
        write_physical_bytes(&mut storage, 0x100, &resident_bytes);
        {
            let mem = Rdram::new(&mut storage);
            backed.activate_for_fetch(VA, &mem).unwrap();
        }
        write_physical_bytes(&mut storage, 0x104, &overlay_bytes);
        {
            let mem = Rdram::new(&mut storage);
            backed.activate_for_fetch(overlay_start, &mem).unwrap();
        }
        assert_ne!(backed.evidence_snapshot(), inactive_evidence);
        assert_eq!(backed.active_segments().len(), 3);
        assert!(backed
            .invalidate_physical_write(0x110, 0x114)
            .unwrap()
            .is_empty());
        assert_eq!(
            backed.invalidate_physical_write(0x100, 0x104).unwrap(),
            vec![GenerationId::new(1)]
        );
        assert_eq!(
            backed.resolve_active(VA),
            Err(GenerationLookupError::NoActiveGeneration { pc: VA })
        );
        assert_eq!(
            backed.resolve_active(overlay_start).unwrap().bank,
            BankId::new(12)
        );
        let resident_tail = GuestPc::new(VA.get() + 12);
        assert_eq!(
            backed.resolve_active(resident_tail),
            Err(GenerationLookupError::NoActiveGeneration { pc: resident_tail })
        );
        assert!(matches!(
            backed.invalidate_physical_write(0x104, 0x104),
            Err(BackedGenerationCatalogErrorV1::InvalidPhysicalWriteRange { .. })
        ));
    }

    /// THE OVERLAY DATA-WRITE PROPERTY. A generation whose invalidation extent
    /// is wider than its digested image -- as in overlays where the
    /// surplus is mutable data -- must survive writes to the surplus and must
    /// still be retired by a write to its text.
    ///
    /// Testing the whole invalidation extent instead cost 419,861 activations
    /// re-hashing 66.8 GB on the route to controller read 600, with 100% of
    /// them attributed to writes outside the digested image.
    #[test]
    fn a_write_outside_the_digested_image_does_not_retire_the_generation() {
        // Image is the first 8 bytes; the invalidation extent runs 16 further
        // bytes past it, standing in for the overlay's mutable data.
        let image_bytes = [0x24, 0x02, 0x00, 0x01, 0x24, 0x03, 0x00, 0x01];
        let image_end = GuestPc::new(VA.get() + 8);
        let invalidation_end = GuestPc::new(VA.get() + 24);
        let overlay = PrecompiledGeneration::new(
            GenerationId::new(1),
            VA,
            image_end,
            VA,
            invalidation_end,
            Sha256::digest(image_bytes).into(),
            vec![PrecompiledShard::new(BankId::new(11), VA, image_end).unwrap()],
        )
        .unwrap();
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(overlay).unwrap();
        let mut backed = BackedPrecompiledGenerationCatalogV1::new(
            catalog,
            vec![PrecompiledGenerationBackingV1::new(
                GenerationId::new(1),
                // The backing tiles the whole invalidation extent, as the
                // constructor requires.
                vec![BackedExecutableSpanV1::new(VA, 0x100, 24).unwrap()],
            )
            .unwrap()],
        )
        .unwrap();

        let mut storage = vec![0u8; 0x200];
        write_physical_bytes(&mut storage, 0x100, &image_bytes);
        {
            let mem = Rdram::new(&mut storage);
            backed.activate_for_fetch(VA, &mem).unwrap();
        }
        assert_eq!(backed.active_generations(), vec![GenerationId::new(1)]);

        // Writes to the DATA tail -- inside the invalidation extent, outside
        // the digested image -- must not retire anything.
        for (start, end) in [(0x108, 0x10c), (0x10c, 0x110), (0x114, 0x118)] {
            assert!(
                backed.invalidate_physical_write(start, end).unwrap().is_empty(),
                "a write to {start:#x}..{end:#x} is outside the digest and must not retire"
            );
        }
        assert_eq!(
            backed.active_generations(),
            vec![GenerationId::new(1)],
            "the generation must still be resident after data writes"
        );

        // A write that straddles the image/data boundary DOES touch digested
        // bytes, so it must retire.
        assert_eq!(
            backed.invalidate_physical_write(0x104, 0x10c).unwrap(),
            vec![GenerationId::new(1)],
            "a write overlapping the digested image must retire"
        );
        assert!(backed.active_generations().is_empty());
    }

    /// The other half: a write landing squarely on executable bytes still
    /// retires. Losing this would let stale translated code run.
    #[test]
    fn a_write_to_executable_bytes_still_retires_the_generation() {
        let image_bytes = [0x24, 0x02, 0x00, 0x01, 0x24, 0x03, 0x00, 0x01];
        let image_end = GuestPc::new(VA.get() + 8);
        let build = || {
            let overlay = PrecompiledGeneration::new(
                GenerationId::new(1),
                VA,
                image_end,
                VA,
                GuestPc::new(VA.get() + 24),
                Sha256::digest(image_bytes).into(),
                vec![PrecompiledShard::new(BankId::new(11), VA, image_end).unwrap()],
            )
            .unwrap();
            let mut catalog = PrecompiledGenerationCatalog::new();
            catalog.register(overlay).unwrap();
            BackedPrecompiledGenerationCatalogV1::new(
                catalog,
                vec![PrecompiledGenerationBackingV1::new(
                    GenerationId::new(1),
                    vec![BackedExecutableSpanV1::new(VA, 0x100, 24).unwrap()],
                )
                .unwrap()],
            )
            .unwrap()
        };

        let mut storage = vec![0u8; 0x200];
        write_physical_bytes(&mut storage, 0x100, &image_bytes);

        // Every word of the digested image retires it.
        for physical in [0x100u32, 0x104] {
            let mut backed = build();
            {
                let mem = Rdram::new(&mut storage);
                backed.activate_for_fetch(VA, &mem).unwrap();
            }
            assert_eq!(
                backed
                    .invalidate_physical_write(physical, physical + 4)
                    .unwrap(),
                vec![GenerationId::new(1)],
                "a write to executable bytes at {physical:#x} must retire"
            );
            assert_eq!(
                backed.resolve_active(VA),
                Err(GenerationLookupError::NoActiveGeneration { pc: VA })
            );
        }
    }

    #[test]
    fn catalog_validation_rejects_a_missing_generated_shard_bank() {
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog
            .register(generation(1, 11, &[0x24, 0x02, 0x00, 0x01]))
            .unwrap();

        assert_eq!(
            catalog.validate_program(&BlockProgram::new()),
            Err(GenerationCatalogError::MissingShardBank {
                generation: GenerationId::new(1),
                bank: BankId::new(11),
            })
        );
    }

    #[test]
    fn catalog_validation_rejects_nonexact_shard_bank_geometry() {
        let bytes = [0x24, 0x02, 0x00, 0x01];
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(generation(1, 11, &bytes)).unwrap();
        let bank = BankId::new(11);
        let program = program_with_bank(
            CodeBank::from_spans(
                bank,
                vec![
                    CodeSpan::new(bank, VA, vec![0x2402_0001]).unwrap(),
                    CodeSpan::new(bank, GuestPc::new(VA.get() + 8), vec![0]).unwrap(),
                ],
            )
            .unwrap(),
        );

        assert!(matches!(
            catalog.validate_program(&program),
            Err(GenerationCatalogError::ShardBankGeometry {
                generation,
                bank: actual_bank,
                actual_spans: 2,
                ..
            }) if generation == GenerationId::new(1) && actual_bank == bank
        ));
    }

    #[test]
    fn catalog_validation_accepts_the_exact_installed_generated_bank() {
        let bytes = [0x24, 0x02, 0x00, 0x01];
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(generation(1, 11, &bytes)).unwrap();
        let bank = BankId::new(11);
        let program = program_with_bank(CodeBank::new(bank, VA, vec![0x2402_0001]).unwrap());

        assert_eq!(catalog.validate_program(&program), Ok(()));
    }

    #[test]
    fn digest_selection_reuses_a_retired_aot_generation() {
        let image_a = [0x24, 0x02, 0x00, 0x01];
        let image_b = [0x24, 0x02, 0x00, 0x02];
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(generation(1, 11, &image_a)).unwrap();
        catalog.register(generation(2, 12, &image_b)).unwrap();
        let mut storage = vec![0u8; 0x200];

        let mut mem = Rdram::new(&mut storage);
        write_image_at(&mut mem, VA, &image_a);
        assert_eq!(
            catalog.resolve_active(VA),
            Err(GenerationLookupError::NoActiveGeneration { pc: VA })
        );
        let a = catalog.activate_for_fetch(VA, &mem).unwrap();
        assert_eq!(a.entry.bank, BankId::new(11));
        assert!(a.newly_activated);
        write_image_at(&mut mem, VA, &image_b);
        assert_eq!(catalog.resolve_active(VA).unwrap().bank, BankId::new(11));
        let b = catalog.activate_for_fetch(VA, &mem).unwrap();
        assert_eq!(b.entry.bank, BankId::new(12));
        assert_eq!(b.retired, vec![GenerationId::new(1)]);
        write_image_at(&mut mem, VA, &image_a);
        let a_again = catalog.activate_for_fetch(VA, &mem).unwrap();
        assert_eq!(a_again.entry.bank, BankId::new(11));
        assert_eq!(a_again.retired, vec![GenerationId::new(2)]);
        assert_eq!(catalog.active_generations(), vec![GenerationId::new(1)]);
    }

    #[test]
    fn unknown_live_digest_is_a_typed_aot_miss() {
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog
            .register(generation(1, 11, &[0x24, 0x02, 0x00, 0x01]))
            .unwrap();
        let mut storage = vec![0u8; 0x200];
        let mut mem = Rdram::new(&mut storage);
        write_image_at(&mut mem, VA, &[0x24, 0x02, 0x00, 0x03]);
        assert!(matches!(
            catalog.activate_for_fetch(VA, &mem),
            Err(GenerationLookupError::AotMiss(AotMiss { .. }))
        ));
        assert!(catalog.active_generations().is_empty());
    }

    #[test]
    fn a_generation_may_end_mid_shard() {
        // Shards tile in fixed blocks, but an image need not be a whole number
        // of them. One observed overlay had 0x5df0 bytes of text inside a
        // 0xddc0 invalidation extent, so one 64 KiB shard cannot fit inside
        // the extent and the image cannot be rounded up to a shard boundary.
        // The final shard is allowed to overhang; the digest covers only
        // [image_start, image_end), so the overhang carries no identity.
        let generation = PrecompiledGeneration::new(
            GenerationId::new(1),
            VA,
            GuestPc::new(VA.get() + 4),
            VA,
            GuestPc::new(VA.get() + 4),
            [0; 32],
            vec![PrecompiledShard::new(BankId::new(1), VA, GuestPc::new(VA.get() + 8)).unwrap()],
        )
        .expect("a shard overhanging image_end is admitted");
        assert_eq!(generation.byte_len(), 4);
    }

    #[test]
    fn a_shard_starting_at_image_end_is_still_rejected() {
        // Relaxing the END must not admit a shard that contributes nothing.
        // This one starts exactly where the image stops, so it is a gap in
        // disguise rather than coverage.
        let error = PrecompiledGeneration::new(
            GenerationId::new(1),
            VA,
            GuestPc::new(VA.get() + 4),
            VA,
            GuestPc::new(VA.get() + 4),
            [0; 32],
            vec![
                PrecompiledShard::new(BankId::new(1), VA, GuestPc::new(VA.get() + 4)).unwrap(),
                PrecompiledShard::new(
                    BankId::new(2),
                    GuestPc::new(VA.get() + 4),
                    GuestPc::new(VA.get() + 8),
                )
                .unwrap(),
            ],
        )
        .unwrap_err();
        assert!(matches!(
            error,
            GenerationCatalogError::ShardCoverage { .. }
        ));
    }

    #[test]
    fn shard_union_must_exactly_tile_the_hashed_image() {
        let error = PrecompiledGeneration::new(
            GenerationId::new(1),
            VA,
            GuestPc::new(VA.get() + 8),
            VA,
            GuestPc::new(VA.get() + 8),
            [0; 32],
            vec![PrecompiledShard::new(BankId::new(1), VA, GuestPc::new(VA.get() + 4)).unwrap()],
        )
        .unwrap_err();
        assert!(matches!(
            error,
            GenerationCatalogError::ShardCoverage { .. }
        ));
    }

    #[test]
    fn overlapping_activation_splits_and_preserves_unaffected_ownership() {
        let resident_bytes = [
            0x24, 0x02, 0x00, 0x01, 0x24, 0x03, 0x00, 0x01, 0x24, 0x04, 0x00, 0x01, 0x24, 0x05,
            0x00, 0x01,
        ];
        let overlay_bytes = [0x24, 0x03, 0x00, 0x02, 0x24, 0x04, 0x00, 0x02];
        let overlay_start = GuestPc::new(VA.get() + 4);
        let overlay_end = GuestPc::new(VA.get() + 12);
        let resident = generation(1, 11, &resident_bytes);
        let overlay = PrecompiledGeneration::new(
            GenerationId::new(2),
            overlay_start,
            overlay_end,
            overlay_start,
            overlay_end,
            Sha256::digest(overlay_bytes).into(),
            vec![PrecompiledShard::new(BankId::new(12), overlay_start, overlay_end).unwrap()],
        )
        .unwrap();
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(resident).unwrap();
        catalog.register(overlay).unwrap();
        let mut storage = vec![0u8; 0x200];
        let mut mem = Rdram::new(&mut storage);
        write_image_at(&mut mem, VA, &resident_bytes);
        catalog.activate_for_fetch(VA, &mem).unwrap();

        write_image_at(&mut mem, overlay_start, &overlay_bytes);
        catalog.activate_for_fetch(overlay_start, &mem).unwrap();

        assert_eq!(
            catalog.active_segments(),
            vec![
                ActiveGenerationSegment {
                    start: VA,
                    end: overlay_start,
                    generation: GenerationId::new(1),
                },
                ActiveGenerationSegment {
                    start: overlay_start,
                    end: overlay_end,
                    generation: GenerationId::new(2),
                },
                ActiveGenerationSegment {
                    start: overlay_end,
                    end: GuestPc::new(VA.get() + 16),
                    generation: GenerationId::new(1),
                },
            ]
        );
        assert_eq!(catalog.resolve_active(VA).unwrap().bank, BankId::new(11));
        assert_eq!(
            catalog.resolve_active(overlay_start).unwrap().bank,
            BankId::new(12)
        );
        assert_eq!(
            catalog
                .resolve_active(GuestPc::new(VA.get() + 12))
                .unwrap()
                .bank,
            BankId::new(11)
        );
    }

    #[test]
    fn overlapping_small_cpu_image_precedes_larger_rom_generation_by_digest() {
        let large_start = VA;
        let small_start = GuestPc::new(VA.get() + 4);
        let large_bytes = [
            0x24, 0x02, 0x00, 0x01, 0x24, 0x03, 0x00, 0x01, 0x24, 0x04, 0x00, 0x01,
        ];
        let small_bytes = [0x24, 0x03, 0x00, 0x02];
        let large = generation(1, 11, &large_bytes);
        let small = PrecompiledGeneration::new(
            GenerationId::new(2),
            small_start,
            GuestPc::new(small_start.get() + 4),
            small_start,
            GuestPc::new(small_start.get() + 4),
            Sha256::digest(small_bytes).into(),
            vec![PrecompiledShard::new(
                BankId::new(12),
                small_start,
                GuestPc::new(small_start.get() + 4),
            )
            .unwrap()],
        )
        .unwrap();
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(large).unwrap();
        catalog.register(small).unwrap();
        let mut storage = vec![0u8; 0x200];
        let mut mem = Rdram::new(&mut storage);

        write_image_at(&mut mem, large_start, &large_bytes);
        write_image_at(&mut mem, small_start, &small_bytes);
        let selected_small = catalog.activate_for_fetch(small_start, &mem).unwrap();
        assert_eq!(selected_small.generation, GenerationId::new(2));
        assert_eq!(selected_small.entry.bank, BankId::new(12));

        write_image_at(&mut mem, large_start, &large_bytes);
        let selected_large = catalog.activate_for_fetch(small_start, &mem).unwrap();
        assert_eq!(selected_large.generation, GenerationId::new(1));
        assert_eq!(selected_large.entry.bank, BankId::new(11));
        assert_eq!(selected_large.retired, vec![GenerationId::new(2)]);
    }

    #[test]
    fn cpu_receipt_tracks_replacement_and_only_overlapping_dma_misses() {
        let a = [0x24, 2, 0, 1, 0, 0, 0, 0];
        let b = [0x24, 2, 0, 2, 0, 0, 0, 0];
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(generation(1, 11, &a)).unwrap();
        catalog.register(generation(2, 12, &b)).unwrap();
        let backing = |id| {
            PrecompiledGenerationBackingV1::new(
                GenerationId::new(id),
                vec![BackedExecutableSpanV1::new(VA, 0x100, 8).unwrap()],
            )
            .unwrap()
        };
        let mut backed =
            BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing(1), backing(2)])
                .unwrap();
        let mut storage = [0u8; 0x120];
        let (_, receipt) = crate::measure_cpu_run(|| {
            let mut fetch = |pc, bytes: &[u8], dma: u32| {
                write_physical_bytes(&mut storage, 0x100, bytes);
                crate::notify_pi_dma_write(dma, 1);
                backed.invalidate_physical_write(0x100, 0x108).unwrap();
                backed
                    .activate_for_fetch(pc, &Rdram::new(&mut storage))
                    .map(|resolution| resolution.entry.bank.get())
            };
            assert_eq!(fetch(VA, &a, 0x100), Ok(11));
            assert_eq!(fetch(VA, &a, 0x100), Ok(11));
            assert!(matches!(
                fetch(VA, &[0xff; 8], 0x108),
                Err(GenerationLookupError::NoGenerationMatched { .. })
            ));
            assert!(matches!(
                fetch(VA, &[0xff; 8], 0x107),
                Err(GenerationLookupError::NoGenerationMatched { .. })
            ));
            assert_eq!(fetch(GuestPc::new(VA.get() + 4), &b, 0x100), Ok(12));
            assert_eq!(fetch(VA, &a, 0x100), Ok(11));
        });
        let mut expected_native = crate::NativeCounts::default();
        expected_native
            .origin_mut(crate::CodeOrigin::ProvenOverlay)
            .activations = 4;
        expected_native
            .origin_mut(crate::CodeOrigin::ProvenOverlay)
            .retirements = 3;
        expected_native.adopted_images = 2;
        assert_eq!(
            receipt.counts(),
            &crate::CpuRunCounts {
                generation_misses: 2,
                generation_misses_after_dma: 1,
                code_replacements: 2,
                native: expected_native,
                ..Default::default()
            }
        );
        println!("{}", serde_json::to_string(&receipt).unwrap());
    }

    #[test]
    fn covered_addresses_are_those_of_the_images_in_any_order() {
        // Overlapping, nested, touching, apart, and one that joins two others.
        let images: [(u32, usize); 8] = [
            (0x400, 4),
            (0x100, 8),
            (0x108, 2),
            (0x11c, 3),
            (0x128, 1),
            (0x300, 2),
            (0x0f0, 2),
            (0x308, 62),
        ];
        for rotation in 0..images.len() {
            let mut catalog = PrecompiledGenerationCatalog::new();
            let mut registered = Vec::new();
            for index in 0..images.len() {
                let id = (index + rotation) % images.len();
                let (offset, words) = images[id];
                let start = GuestPc::new(VA.get() + offset);
                let id = id as u64 + 1;
                let bytes = vec![id as u8; 4 * words];
                catalog
                    .register(generation_at(id, 10 + id, start, &bytes))
                    .unwrap();
                registered.push(start.get()..start.get() + 4 * words as u32);
                for pc in (VA.get()..VA.get() + 0x440).step_by(2) {
                    let held = registered.iter().any(|image| image.contains(&pc));
                    assert_eq!(catalog.covers(GuestPc::new(pc)), held, "{pc:#x}");
                }
            }
            assert_eq!(catalog.covered.len(), 3, "{:?}", catalog.covered);
        }
    }

    #[test]
    fn cpu_receipt_lazy_overlay_retry_preserves_indirect_provenance() {
        use crate::{BlockExit, CpuFault, CpuFaultKind, ProgramArtifactIdentity};
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(generation(1, 11, &[0; 4])).unwrap();
        let mut ctx = RecompContext::new();
        let mut program = BlockProgram::new();
        let mut mem = Rdram::new(&mut []);
        let bank = BankId::new(11);
        let budget = InstructionBudget::new(2).unwrap();
        program
            .register(
                CodeBank::new(bank, VA, vec![0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    |entry, _, _, _| BlockRun::new(BlockExit::Yield(entry), 1),
                    ProgramArtifactIdentity::new([1; 32]),
                ),
            )
            .unwrap();
        let (_, receipt) = crate::measure_cpu_run(|| {
            ctx.record_indirect_transfer(10, 0x8000_0000, 8, VA.get(), None);
            let fault = program.run(
                ExecutionKey::new(BankId::new(10), VA),
                budget,
                &mut ctx,
                &mut mem,
            );
            let BlockExit::Fault(
                fault @ CpuFault {
                    kind: CpuFaultKind::UnknownBank,
                    ..
                },
            ) = fault.exit
            else {
                panic!("expected a cold generation lookup");
            };
            let mut other_ctx = ctx.clone();
            let selected = catalog
                .activate_for_fault_with(fault, &mut ctx, |_| 0)
                .unwrap();
            catalog
                .activate_for_fault_with(fault, &mut other_ctx, |_| 0)
                .unwrap();
            assert_eq!(
                program
                    .run(selected.entry, budget, &mut ctx, &mut mem)
                    .instructions,
                1
            );
        });
        let mut expected_native = crate::NativeCounts::default();
        expected_native
            .origin_mut(crate::CodeOrigin::ProvenResident)
            .entries = 1;
        expected_native
            .origin_mut(crate::CodeOrigin::ProvenResident)
            .instructions = 1;
        expected_native
            .origin_mut(crate::CodeOrigin::ProvenOverlay)
            .activations = 1;
        expected_native.adopted_images = 1;
        assert_eq!(
            receipt.counts(),
            &crate::CpuRunCounts {
                verified_aot_entries: 1,
                verified_indirect_transfers: 1,
                native: expected_native,
                ..Default::default()
            }
        );
    }

    #[test]
    fn kuseg_generation_requires_both_matching_rdram_digest_and_live_tlb_correspondence() {
        const KUSEG_VA: GuestPc = GuestPc::new(0x0010_0400);
        const PHYS_START: u32 = 0x0000_0400;
        const LEN: usize = 0x1800; // spans two 4 KiB pages (0x0010_0400..0x0010_1c00)
        let bytes: Vec<u8> = (0..LEN as u32)
            .map(|i| ((i.wrapping_mul(17) ^ 0x5a) & 0xff) as u8)
            .collect();
        let gen_id = GenerationId::new(42);
        let bank_id = BankId::new(900);
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog
            .register(generation_at(gen_id.get(), bank_id.get(), KUSEG_VA, &bytes))
            .unwrap();
        let backing = PrecompiledGenerationBackingV1::new(
            gen_id,
            vec![BackedExecutableSpanV1::new(KUSEG_VA, PHYS_START, LEN as u32).unwrap()],
        )
        .unwrap();
        let mut backed = BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing]).unwrap();
        assert!(backed.has_tlb_mapped_generations());

        let mut storage = vec![0u8; 0x0020_0000];
        write_physical_bytes(&mut storage, PHYS_START, &bytes);
        let mem = Rdram::new(&mut storage);

        // Helper: install a 1 MiB Global+Valid TLB entry mapping 0x0010_0000..0x0020_0000 -> phys_base.
        let make_ctx = |phys_base: u32, valid: bool, global: bool, asid: u8, page_mask: u32| {
            let mut ctx = RecompContext::new();
            ctx.initialize_invalid_tlb_entries();
            let flags = u32::from(global) | (u32::from(valid) << 1) | (1 << 2) | (3 << 3);
            ctx.write_cop0(0, 31);
            ctx.write_cop0(5, page_mask);
            ctx.write_cop0_64(10, u64::from(asid));
            ctx.write_cop0(2, u32::from(global)); // even page invalid
            ctx.write_cop0(3, (phys_base >> 6) | flags); // odd page -> 0x0010_0000..0x0020_0000
            ctx.tlbwi_record();
            ctx
        };

        // 1. Exact matching TLB + matching RDRAM digest -> activates cleanly.
        let good_ctx = make_ctx(0x0000_0000, true, true, 0, 0x001f_e000);
        assert!(backed.backing_matches_live_tlb(gen_id, &good_ctx));
        let res = backed
            .activate_for_fetch_with_tlb_context(KUSEG_VA, &good_ctx, &mem)
            .expect("matching TLB and digest must activate");
        assert_eq!(res.generation, gen_id);
        assert_eq!(res.entry, ExecutionKey::new(bank_id, KUSEG_VA));
        assert!(backed.retire_tlb_mismatched(&good_ctx).is_empty());

        // 2. Remapped TLB pointing 0x0010_0000 to a different physical base (0x0010_0000):
        //    retire_tlb_mismatched retires the active generation and activation refuses even
        //    though physical 0x0000_0400 still contains the expected bytes!
        let remapped_ctx = make_ctx(0x0010_0000, true, true, 0, 0x001f_e000);
        assert!(!backed.backing_matches_live_tlb(gen_id, &remapped_ctx));
        assert_eq!(backed.retire_tlb_mismatched(&remapped_ctx), vec![gen_id]);
        assert!(matches!(
            backed.activate_for_fetch_with_tlb_context(KUSEG_VA, &remapped_ctx, &mem),
            Err(GenerationLookupError::AotMiss(_))
        ));

        // 3. Invalid page (V=0) -> refused.
        let invalid_v_ctx = make_ctx(0x0000_0000, false, true, 0, 0x001f_e000);
        assert!(matches!(
            backed.activate_for_fetch_with_tlb_context(KUSEG_VA, &invalid_v_ctx, &mem),
            Err(GenerationLookupError::AotMiss(_))
        ));

        // 4. Non-global entry with mismatched ASID -> refused; matching ASID -> activates.
        let mut non_global_ctx = make_ctx(0x0000_0000, true, false, 5, 0x001f_e000);
        non_global_ctx.write_cop0_64(10, 6); // live ASID 6 != entry ASID 5
        assert!(matches!(
            backed.activate_for_fetch_with_tlb_context(KUSEG_VA, &non_global_ctx, &mem),
            Err(GenerationLookupError::AotMiss(_))
        ));
        non_global_ctx.write_cop0_64(10, 5);
        assert!(backed
            .activate_for_fetch_with_tlb_context(KUSEG_VA, &non_global_ctx, &mem)
            .is_ok());

        // 5. Competing overlapping TLB entry (MultipleTlbMatches) -> refused.
        let mut overlap_ctx = make_ctx(0x0000_0000, true, true, 0, 0x001f_e000);
        let duplicate = overlap_ctx.tlb_entries[31];
        overlap_ctx.tlb_entries.write(30, duplicate);
        assert_eq!(backed.retire_tlb_mismatched(&overlap_ctx), vec![gen_id]);
        assert!(matches!(
            backed.activate_for_fetch_with_tlb_context(KUSEG_VA, &overlap_ctx, &mem),
            Err(GenerationLookupError::AotMiss(_))
        ));

        // 6. Partial second-page mismatch (4 KiB page 0x0010_0000 matches, 0x0010_1000 remapped) -> refused.
        let mut partial_ctx = RecompContext::new();
        partial_ctx.initialize_invalid_tlb_entries();
        let flags = 0b111 | (3 << 3);
        partial_ctx.write_cop0(0, 0);
        partial_ctx.write_cop0(5, 0); // 4 KiB pages
        partial_ctx.write_cop0_64(10, 0x0010_0000);
        partial_ctx.write_cop0(2, (0x0000_0000 >> 6) | flags); // 0x0010_0000 -> 0x0000_0000 (matches!)
        partial_ctx.write_cop0(3, (0x0002_0000 >> 6) | flags); // 0x0010_1000 -> 0x0002_0000 (WRONG!)
        partial_ctx.tlbwi_record();
        assert!(!backed.backing_matches_live_tlb(gen_id, &partial_ctx));
        assert!(matches!(
            backed.activate_for_fetch_with_tlb_context(KUSEG_VA, &partial_ctx, &mem),
            Err(GenerationLookupError::AotMiss(_))
        ));
    }

    #[test]
    fn context_free_activation_refuses_kuseg_and_live_dispatch_retires_stale_tlb_generations() {
        use crate::execution::{
            BlockProgram, BlockRun, CatalogBlockProgramV1, CodeBank, InstructionBudget,
            NoLateHostBindings, ProgramArtifactIdentity,
        };
        use crate::runtime::HostFunctionCatalogV1;
        use crate::{BlockExit, CpuFault, CpuFaultKind};
        use std::cell::RefCell;

        const KUSEG_VA: GuestPc = GuestPc::new(0x0010_0400);
        const PHYS_START: u32 = 0x0000_0400;
        const IMAGE_LEN: u32 = 0x1000; // Spans 0x0010_0400..0x0010_1400 (two 4 KiB pages)

        let mut storage = vec![0u8; 0x0020_0000];
        let mut image_bytes = vec![0u8; IMAGE_LEN as usize];
        for (idx, chunk) in image_bytes.chunks_exact_mut(4).enumerate() {
            chunk.copy_from_slice(&(0x2402_0000u32 | (idx as u32 & 0xffff)).to_be_bytes());
        }
        write_physical_bytes(&mut storage, PHYS_START, &image_bytes);
        let bank_id = BankId::new(0x9002);
        let gen_id = GenerationId::new(2);
        let generation = generation_at(gen_id.get(), bank_id.get(), KUSEG_VA, &image_bytes);
        let backing = PrecompiledGenerationBackingV1::new(
            gen_id,
            vec![BackedExecutableSpanV1::new(KUSEG_VA, PHYS_START, IMAGE_LEN).unwrap()],
        )
        .unwrap();

        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(generation).unwrap();
        let mut backed = BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing]).unwrap();

        // B1: Context-free `activate_for_fetch` MUST refuse TLB-mapped KUSEG generations
        // even when physical RDRAM bytes match the expected digest.
        {
            let mem = Rdram::new(&mut storage);
            assert!(matches!(
                backed.activate_for_fetch(KUSEG_VA, &mem),
                Err(GenerationLookupError::AotMiss(_))
            ));
            assert!(matches!(
                backed.resolve_active(KUSEG_VA),
                Err(GenerationLookupError::NoActiveGeneration { .. })
            ));
        }

        // Helper: install two 4 KiB pages covering 0x0010_0000..0x0010_2000 -> phys 0..0x2000.
        let install_good_tlb = |ctx: &mut RecompContext, global: bool, asid: u8| {
            ctx.initialize_invalid_tlb_entries();
            let flags = u32::from(global) | (1 << 1) | (1 << 2) | (3 << 3);
            ctx.write_cop0(0, 0);
            ctx.write_cop0(5, 0); // 4 KiB
            ctx.write_cop0_64(10, 0x0010_0000 | u64::from(asid));
            ctx.write_cop0(2, (0x0000_0000 >> 6) | flags);
            ctx.write_cop0(3, (0x0000_1000 >> 6) | flags);
            ctx.tlbwi_record();
        };

        // B2(b): Failed revalidation after corrupting RDRAM (while TLB still matches)
        // MUST retire the previously active generation without any manual retire call.
        let mut ctx = RecompContext::new();
        install_good_tlb(&mut ctx, true, 0);
        {
            let mem = Rdram::new(&mut storage);
            backed
                .activate_for_fetch_with_tlb_context(KUSEG_VA, &ctx, &mem)
                .expect("initial activation succeeds");
            assert_eq!(
                backed.resolve_active(KUSEG_VA),
                Ok(ExecutionKey::new(bank_id, KUSEG_VA))
            );
        }
        // Corrupt one byte of RDRAM while TLB stays intact.
        storage[(PHYS_START as usize) ^ 3] ^= 0xff;
        {
            let mem = Rdram::new(&mut storage);
            assert!(matches!(
                backed.activate_for_fetch_with_tlb_context(KUSEG_VA, &ctx, &mem),
                Err(GenerationLookupError::AotMiss(_))
            ));
            assert!(
                matches!(
                    backed.resolve_active(KUSEG_VA),
                    Err(GenerationLookupError::NoActiveGeneration { .. })
                ),
                "failed revalidation must retire stale active generation"
            );
        }
        // Restore RDRAM byte for live dispatch tests.
        storage[(PHYS_START as usize) ^ 3] ^= 0xff;

        // B2(a): Actual live `CatalogBlockProgramV1` dispatch MUST retire and refuse
        // executing stale active KUSEG generations after TLB changes without manual retire!
        fn dummy_runner(
            entry: ExecutionKey,
            _budget: InstructionBudget,
            ctx: &mut RecompContext,
            _mem: &mut Rdram<'_>,
        ) -> BlockRun {
            // When entered at `KUSEG_VA + 4`, simulate an in-block `tlbwi` that remaps
            // page 2 and then attempts a direct same-bank `Transfer` to `KUSEG_VA`.
            if entry.pc.get() == KUSEG_VA.get() + 4 {
                let flags = (1 << 1) | (1 << 2) | (3 << 3);
                ctx.write_cop0(0, 0);
                ctx.write_cop0(5, 0);
                ctx.write_cop0_64(10, 0x0010_0005);
                ctx.write_cop0(2, (0x0000_0000 >> 6) | flags);
                ctx.write_cop0(3, (0x0002_0000 >> 6) | flags);
                ctx.tlbwi_record();
                return BlockRun {
                    instructions: 1,
                    exit: BlockExit::Transfer(ExecutionKey::new(entry.bank, KUSEG_VA)),
                };
            }
            BlockRun {
                instructions: 1,
                exit: BlockExit::Yield(entry),
            }
        }
        let code_words: Vec<u32> = image_bytes
            .chunks_exact(4)
            .map(|c| u32::from_be_bytes(c.try_into().unwrap()))
            .collect();
        let mut program = BlockProgram::new();
        program
            .register(
                CodeBank::new(bank_id, KUSEG_VA, code_words).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank_id,
                    dummy_runner,
                    ProgramArtifactIdentity::new([0x71; 32]),
                ),
            )
            .unwrap();
        let catalog_prog = CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank_id, KUSEG_VA),
            InstructionBudget::new(16).unwrap(),
        )
        .unwrap();
        let hosts = HostFunctionCatalogV1::new(Vec::new()).unwrap();
        let gen_cell = RefCell::new(backed);

        let mut activate_and_check_retired =
            |mutate: &dyn Fn(&mut RecompContext), label: &str| {
            let mut c = RecompContext::new();
            install_good_tlb(&mut c, false, 5);
            let mut mem = Rdram::new(&mut storage);
            gen_cell
                .borrow_mut()
                .activate_for_fetch_with_tlb_context(KUSEG_VA, &c, &mem)
                .expect("fresh activation must succeed");
            // Confirm dispatch runs while TLB matches.
            let ok_run = catalog_prog
                .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                    ExecutionKey::new(bank_id, KUSEG_VA),
                    &hosts,
                    &NoLateHostBindings,
                    &gen_cell,
                    InstructionBudget::new(16).unwrap(),
                    &mut c,
                    &mut mem,
                )
                .expect("dispatch succeeds before TLB mutation");
            assert_eq!(ok_run.instructions, 1, "{label}: expected 1 instruction before mutation");

            // Mutate TLB/ASID/Status WITHOUT calling any manual retire helper.
            mutate(&mut c);

            let blocked = catalog_prog
                .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                    ExecutionKey::new(bank_id, KUSEG_VA),
                    &hosts,
                    &NoLateHostBindings,
                    &gen_cell,
                    InstructionBudget::new(16).unwrap(),
                    &mut c,
                    &mut mem,
                )
                .expect("dispatch returns NoActiveGeneration fault cleanly");
            assert_eq!(
                blocked.instructions, 0,
                "{label}: stale KUSEG generation must execute 0 instructions after mutation"
            );
            assert_eq!(
                blocked.exit,
                BlockExit::Fault(CpuFault {
                    at: ExecutionKey::new(bank_id, KUSEG_VA),
                    kind: CpuFaultKind::NoActiveGeneration,
                }),
                "{label}: expected NoActiveGeneration after mutation"
            );
            assert!(
                matches!(
                    gen_cell.borrow().resolve_active(KUSEG_VA),
                    Err(GenerationLookupError::NoActiveGeneration { .. })
                ),
                "{label}: active table must have retired the stale generation"
            );
        };

        // (i) tlbwi remapping page 2 (0x0010_1000) to a different physical page
        activate_and_check_retired(
            &|c| {
                let flags = (1 << 1) | (1 << 2) | (3 << 3);
                c.write_cop0(0, 0);
                c.write_cop0(5, 0);
                c.write_cop0_64(10, 0x0010_0005);
                c.write_cop0(2, (0x0000_0000 >> 6) | flags);
                c.write_cop0(3, (0x0002_0000 >> 6) | flags);
                c.tlbwi_record();
            },
            "tlbwi page-2 remap",
        );

        // (ii) mtc0 EntryHi ASID change (5 -> 6)
        activate_and_check_retired(
            &|c| {
                c.write_cop0_64(10, 0x0010_0006);
            },
            "EntryHi ASID change",
        );

        // (iii) tlbwi clearing V=0 on page 1
        activate_and_check_retired(
            &|c| {
                let flags_invalid = (1 << 2) | (3 << 3); // V=0
                let flags_valid = (1 << 1) | (1 << 2) | (3 << 3);
                c.write_cop0(0, 0);
                c.write_cop0(5, 0);
                c.write_cop0_64(10, 0x0010_0005);
                c.write_cop0(2, (0x0000_0000 >> 6) | flags_invalid);
                c.write_cop0(3, (0x0000_1000 >> 6) | flags_valid);
                c.tlbwi_record();
            },
            "tlbwi V=0",
        );

        // (iv) duplicate overlapping TLB entry in slot 1
        activate_and_check_retired(
            &|c| {
                let dup = c.tlb_entries[0];
                c.tlb_entries.write(1, dup);
            },
            "duplicate overlapping TLB entry",
        );

        // (v) Status.ERL=1 (KUSEG bypasses TLB as direct physical 0x0010_0400 != 0x0000_0400)
        activate_and_check_retired(
            &|c| {
                c.write_cop0(12, c.cop0_status | (1 << 2));
            },
            "Status.ERL=1",
        );

        // (vi) In-block `tlbwi` followed by a direct same-bank `BlockExit::Transfer`
        // MUST NOT execute the transferred target inside the same dispatch; the
        // dispatcher must detect the TLB state change, retire the stale generation,
        // and stop with `NoActiveGeneration`.
        {
            let mut c = RecompContext::new();
            install_good_tlb(&mut c, false, 5);
            let mut mem = Rdram::new(&mut storage);
            gen_cell
                .borrow_mut()
                .activate_for_fetch_with_tlb_context(KUSEG_VA, &c, &mem)
                .expect("fresh activation must succeed");
            let stopped = catalog_prog
                .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                    ExecutionKey::new(bank_id, GuestPc::new(KUSEG_VA.get() + 4)),
                    &hosts,
                    &NoLateHostBindings,
                    &gen_cell,
                    InstructionBudget::new(16).unwrap(),
                    &mut c,
                    &mut mem,
                )
                .expect("dispatch cleanly returns NoActiveGeneration after in-block tlbwi");
            assert_eq!(stopped.instructions, 1);
            assert_eq!(
                stopped.exit,
                BlockExit::Fault(CpuFault {
                    at: ExecutionKey::new(bank_id, KUSEG_VA),
                    kind: CpuFaultKind::NoActiveGeneration,
                })
            );
            assert!(matches!(
                gen_cell.borrow().resolve_active(KUSEG_VA),
                Err(GenerationLookupError::NoActiveGeneration { .. })
            ));
        }
    }

    #[test]
    fn backed_catalog_caches_tlb_membership_overlap_and_active_ranges() {
        let image_a = 0x0000_0000u32.to_be_bytes();
        let image_b = 0x2402_0001u32.to_be_bytes();
        let digest_a: [u8; 32] = Sha256::digest(image_a).into();
        let digest_b: [u8; 32] = Sha256::digest(image_b).into();

        let direct_a = PrecompiledGeneration::new(
            GenerationId::new(10),
            GuestPc::new(0x8001_0000),
            GuestPc::new(0x8001_0004),
            GuestPc::new(0x8001_0000),
            GuestPc::new(0x8001_0004),
            digest_a,
            vec![PrecompiledShard::new(
                BankId::new(100),
                GuestPc::new(0x8001_0000),
                GuestPc::new(0x8001_0004),
            )
            .unwrap()],
        )
        .unwrap();
        let direct_b = PrecompiledGeneration::new(
            GenerationId::new(20),
            GuestPc::new(0x8002_0000),
            GuestPc::new(0x8002_0004),
            GuestPc::new(0x8002_0000),
            GuestPc::new(0x8002_0004),
            digest_b,
            vec![PrecompiledShard::new(
                BankId::new(200),
                GuestPc::new(0x8002_0000),
                GuestPc::new(0x8002_0004),
            )
            .unwrap()],
        )
        .unwrap();

        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog.register(direct_a).unwrap();
        catalog.register(direct_b).unwrap();
        let mut backed = BackedPrecompiledGenerationCatalogV1::new(
            catalog,
            vec![
                PrecompiledGenerationBackingV1::new(
                    GenerationId::new(10),
                    vec![BackedExecutableSpanV1::new(
                        GuestPc::new(0x8001_0000),
                        0x0001_0000,
                        4,
                    )
                    .unwrap()],
                )
                .unwrap(),
                PrecompiledGenerationBackingV1::new(
                    GenerationId::new(20),
                    vec![BackedExecutableSpanV1::new(
                        GuestPc::new(0x8002_0000),
                        0x0002_0000,
                        4,
                    )
                    .unwrap()],
                )
                .unwrap(),
            ],
        )
        .unwrap();

        assert!(!backed.has_tlb_mapped_generations());
        assert!(!backed.bank_has_tlb_mapped_generation(BankId::new(100)));
        assert!(!backed.is_empty());
        assert!(!backed.overlaps_range(GuestPc::new(0x8000_0400), GuestPc::new(0x8001_0000)));
        assert!(backed.overlaps_range(GuestPc::new(0x8000_FFFC), GuestPc::new(0x8001_0004)));
        assert!(!backed.overlaps_range(GuestPc::new(0x8001_0004), GuestPc::new(0x8002_0000)));
        assert!(backed.active_generation_indices().is_empty());
        assert!(backed.active_physical_invalidation_ranges().is_empty());

        let mut storage = vec![0u8; 0x30000];
        let mem = Rdram::new(&mut storage);
        backed
            .activate_for_fetch(GuestPc::new(0x8001_0000), &mem)
            .unwrap();
        assert_eq!(backed.active_generation_indices(), vec![0]);
        assert_eq!(
            backed.active_physical_invalidation_ranges(),
            vec![(0x0001_0000, 0x0001_0004)]
        );

        backed.invalidate_physical_write(0x0001_0000, 0x0001_0004).unwrap();
        assert!(backed.active_generation_indices().is_empty());
        assert!(backed.active_physical_invalidation_ranges().is_empty());

        // A catalog with a KUSEG TLB-mapped generation caches membership accurately.
        let tlb_gen = PrecompiledGeneration::new(
            GenerationId::new(30),
            GuestPc::new(0x7000_0000),
            GuestPc::new(0x7000_0004),
            GuestPc::new(0x7000_0000),
            GuestPc::new(0x7000_0004),
            digest_a,
            vec![PrecompiledShard::new(
                BankId::new(300),
                GuestPc::new(0x7000_0000),
                GuestPc::new(0x7000_0004),
            )
            .unwrap()],
        )
        .unwrap();
        let mut tlb_cat = PrecompiledGenerationCatalog::new();
        tlb_cat.register(tlb_gen).unwrap();
        let tlb_backed = BackedPrecompiledGenerationCatalogV1::new(
            tlb_cat,
            vec![PrecompiledGenerationBackingV1::new(
                GenerationId::new(30),
                vec![BackedExecutableSpanV1::new(
                    GuestPc::new(0x7000_0000),
                    0x0001_0000,
                    4,
                )
                .unwrap()],
            )
            .unwrap()],
        )
        .unwrap();
        assert!(tlb_backed.has_tlb_mapped_generations());
        assert!(tlb_backed.bank_has_tlb_mapped_generation(BankId::new(300)));
        assert!(!tlb_backed.bank_has_tlb_mapped_generation(BankId::new(100)));
    }
