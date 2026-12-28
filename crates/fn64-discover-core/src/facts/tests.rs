    use super::*;

    fn evaluated_receipt() -> EvaluatedImageReceiptV1 {
        EvaluatedImageReceiptV1 {
            evaluator: MaterializationEvaluatorV1::HeaderedRawDeflateSequenceV1 { stream_count: 1 },
            source: MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x2000,
                rom_end: 0x2040,
                cursor: 4,
            },
            source_sha256: "11".repeat(32),
            output_len: 8,
            output_sha256: "22".repeat(32),
            streams: vec![MaterializedImageStreamV1 {
                source_range: MaterializedByteRangeV1 { start: 4, end: 32 },
                encoded_range: MaterializedByteRangeV1 { start: 10, end: 32 },
                output_range: MaterializedByteRangeV1 { start: 0, end: 8 },
                declared_output_len: 8,
                source_sha256: "33".repeat(32),
                output_sha256: "22".repeat(32),
            }],
            trailing_suffix: MaterializedImageSuffixV1 {
                offset: 32,
                len: 32,
                sha256: "44".repeat(32),
            },
        }
    }

    fn prove_bank(db: &mut FactDb, bank: &str, facts: Vec<usize>) {
        db.conclude(format!("bank:{bank}"), ProofState::Proven, facts, "test")
            .unwrap();
    }

    fn banks(fact: &Fact) -> Vec<String> {
        fact.referenced_banks()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn indirect_target_domain_projection_is_guard_bounded_and_fail_closed() {
        let analysis = |state, kind, targets| Fact::IndirectTransferAnalysis {
            site: BankAddr::new("bank", 0x8000_0040),
            via_call: false,
            state,
            kind,
            targets,
            memory_sources: vec![0x8000_1000],
        };

        let domain = analysis(
            IndirectTransferState::Bounded,
            Some(IndirectTransferKind::JumpTable),
            vec![0x8000_0090, 0x8000_0080, 0x8000_0090],
        )
        .indirect_target_domain_v1()
        .expect("guard-bounded jump table has an exclusion-only domain");
        assert_eq!(
            domain.basis,
            IndirectTargetDomainBasisV1::GuardBoundedFinite
        );
        assert_eq!(domain.targets, vec![0x8000_0080, 0x8000_0090]);

        for fact in [
            analysis(
                IndirectTransferState::Exhaustive,
                Some(IndirectTransferKind::JumpTable),
                vec![0x8000_0080],
            ),
            analysis(
                IndirectTransferState::Open,
                Some(IndirectTransferKind::JumpTable),
                vec![0x8000_0080],
            ),
            analysis(
                IndirectTransferState::Bounded,
                Some(IndirectTransferKind::MemoryValueSet),
                vec![0x8000_0080],
            ),
            analysis(
                IndirectTransferState::Bounded,
                Some(IndirectTransferKind::JumpTable),
                vec![],
            ),
        ] {
            assert!(fact.indirect_target_domain_v1().is_none());
        }
    }

    #[test]
    fn referenced_banks_covers_edges_globals_and_nested_entry_evidence() {
        let a = BankAddr::new("a", 0x8000_0000);
        let b = BankAddr::new("b", 0x8010_0000);
        let c = BankAddr::new("c", 0x8020_0000);
        assert_eq!(
            banks(&Fact::DirectCall {
                source: a.clone(),
                target: b.clone()
            }),
            vec!["a", "b"]
        );
        assert_eq!(
            banks(&Fact::ResolvedCall {
                source: a.clone(),
                target: b.clone()
            }),
            vec!["a", "b"]
        );
        assert_eq!(
            banks(&Fact::ObservedIndirectTarget {
                site: a.clone(),
                target: b.clone(),
                trace: "t".into()
            }),
            vec!["a", "b"]
        );
        assert_eq!(
            banks(&Fact::TableEntry {
                table: a.clone(),
                index: 0,
                target: b.clone()
            }),
            vec!["a", "b"]
        );
        assert!(banks(&Fact::LoadImageTableRecord {
            table: "dma".into(),
            bank: None,
            table_space: RomAddressSpace::Physical,
            table_offset: 0,
            index: 0,
            source_space: MappingAddressSpace::PhysicalRom,
            source_start: 0,
            source_end: 4,
            destination_space: MappingAddressSpace::PhysicalRom,
            destination_start: 4,
            destination_end: 8,
        })
        .is_empty());
        let evaluated = Fact::EvaluatedImage {
            bank: "image".into(),
            va_start: 0x8020_0000,
            va_end: 0x8020_0008,
            receipt: evaluated_receipt(),
        };
        assert_eq!(evaluated.primary_bank(), Some("image"));
        assert_eq!(banks(&evaluated), vec!["image"]);

        let nested = [
            FunctionEntryEvidence::DirectJal {
                call_site: a.clone(),
            },
            FunctionEntryEvidence::ResolvedJalr {
                call_site: a.clone(),
                construction_start: c.clone(),
            },
            FunctionEntryEvidence::ExhaustiveIndirectCall {
                call_site: a.clone(),
                kind: IndirectCallEvidenceKind::MemoryValueSet,
                memory_sources: vec![c.clone()],
            },
            FunctionEntryEvidence::SemanticCallableArgument {
                call_site: a.clone(),
                callee: c.clone(),
                pointer_register: 5,
                contract: SemanticCallableContract::CallbackRegistry {
                    dispatcher: c.clone(),
                    callback_store_site: a.clone(),
                    list_insert_site: c.clone(),
                    jalr_site: c.clone(),
                },
            },
            FunctionEntryEvidence::Prologue {
                stack_adjust: a.clone(),
                frame_size: 16,
                pattern: ProloguePattern::SavesReturnAddress,
                corroborating_site: c.clone(),
            },
            FunctionEntryEvidence::ArgumentHomeSpillLeaf {
                predecessor_return: a.clone(),
                spill_site: b.clone(),
                argument_index: 0,
                return_site: c.clone(),
            },
            FunctionEntryEvidence::TableEntry {
                table: c.clone(),
                index: 1,
            },
        ];
        for evidence in nested {
            let referenced = banks(&Fact::FunctionEntryClaim {
                target: b.clone(),
                detector: CandidateDetector::TableDerived,
                evidence,
                proposed_state: ProofState::Supported,
            });
            assert!(referenced.iter().any(|bank| bank == "b"));
            assert!(referenced.len() >= 2);
        }

        // Single-bank variants exercise every remaining top-level arm.
        let single_bank = [
            Fact::BlockStart {
                bank: "a".into(),
                pc: a.pc,
            },
            Fact::LoadsFrom {
                site: a.clone(),
                address: 0,
            },
            Fact::ObservedExecutedCode {
                site: a.clone(),
                trace: "t".into(),
                sequence: 0,
            },
            Fact::IndirectTransferAnalysis {
                site: a.clone(),
                via_call: false,
                state: IndirectTransferState::Open,
                kind: None,
                targets: vec![],
                memory_sources: vec![],
            },
            Fact::RomMapping {
                bank: "a".into(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0,
                rom_end: 4,
                va_start: a.pc,
                va_end: a.pc + 4,
            },
            Fact::ExecutableRange {
                bank: "a".into(),
                va_start: a.pc,
                va_end: a.pc + 4,
            },
            Fact::Evidence {
                subject: a.clone(),
                note: "e".into(),
            },
        ];
        for fact in &single_bank {
            assert_eq!(banks(fact), vec!["a"]);
        }
        assert_eq!(
            banks(&Fact::LoadImageTableRecord {
                table: "dma".into(),
                bank: Some("a".into()),
                table_space: RomAddressSpace::Physical,
                table_offset: 0,
                index: 0,
                source_space: MappingAddressSpace::PhysicalRom,
                source_start: 0,
                source_end: 4,
                destination_space: MappingAddressSpace::Vram,
                destination_start: a.pc,
                destination_end: a.pc + 4,
            }),
            vec!["a"]
        );
        assert_eq!(
            banks(&Fact::FunctionEntryClaim {
                target: b,
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            }),
            vec!["b"]
        );
    }

    #[test]
    fn projection_preserves_cross_bank_edges_globals_and_conclusion_indices() {
        let mut db = FactDb::new();
        let edge = db.insert(Fact::DirectCall {
            source: BankAddr::new("source", 0x8000_0000),
            target: BankAddr::new("target", 0x8010_0000),
        });
        let target_detail = db.insert(Fact::BlockStart {
            bank: "target".into(),
            pc: 0x8010_0000,
        });
        db.insert(Fact::BlockStart {
            bank: "irrelevant".into(),
            pc: 0x8020_0000,
        });
        let global = db.insert(Fact::LoadImageTableRecord {
            table: "dma".into(),
            bank: None,
            table_space: RomAddressSpace::Physical,
            table_offset: 0,
            index: 0,
            source_space: MappingAddressSpace::PhysicalRom,
            source_start: 0,
            source_end: 4,
            destination_space: MappingAddressSpace::PhysicalRom,
            destination_start: 4,
            destination_end: 8,
        });
        let _ = (edge, target_detail);
        db.conclude("global", ProofState::Open, vec![], "unscoped")
            .unwrap();
        db.conclude(
            load_image_table_record_subject("dma", 0),
            ProofState::Proven,
            vec![global, global],
            "dma",
        )
        .unwrap();

        let index = FactProjectionIndex::new(&db).unwrap();
        for bank in ["source", "target"] {
            let projected = index.project(bank);
            assert!(projected
                .facts()
                .iter()
                .any(|fact| matches!(fact, Fact::DirectCall { .. })));
            assert!(projected
                .facts()
                .iter()
                .any(|fact| matches!(fact, Fact::LoadImageTableRecord { bank: None, .. })));
            assert!(!projected
                .facts()
                .iter()
                .any(|fact| matches!(fact, Fact::BlockStart { bank, .. } if bank == "irrelevant")));
            for conclusion in projected.conclusions() {
                assert!(conclusion
                    .justified_by
                    .iter()
                    .all(|fact| *fact < projected.facts().len()));
            }
            assert!(projected.conclusion("global").is_some());
            let duplicate = &projected
                .conclusion(&load_image_table_record_subject("dma", 0))
                .unwrap()
                .justified_by;
            assert_eq!(duplicate.len(), 2);
            assert_eq!(duplicate[0], duplicate[1]);
        }
    }

    #[test]
    fn projection_keeps_foreign_claim_but_scopes_merged_conclusion_to_target() {
        let source = BankAddr::new("source", 0x8000_0000);
        let target = BankAddr::new("target", 0x8010_0000);
        let mut db = FactDb::new();
        let claim = db.insert(Fact::FunctionEntryClaim {
            target: target.clone(),
            detector: CandidateDetector::JalTarget,
            evidence: FunctionEntryEvidence::DirectJal { call_site: source },
            proposed_state: ProofState::Proven,
        });
        let subject = function_entry_subject(&target);
        db.conclude(&subject, ProofState::Proven, vec![claim], "direct_jal")
            .unwrap();

        let index = FactProjectionIndex::new(&db).unwrap();
        let source_projection = index.project("source");
        assert_eq!(source_projection.facts().len(), 1);
        assert!(source_projection.conclusion(&subject).is_none());

        let target_projection = index.project("target");
        assert_eq!(target_projection.facts().len(), 1);
        assert_eq!(
            target_projection.conclusion(&subject).unwrap().justified_by,
            vec![0]
        );
    }

    #[test]
    fn projection_assigns_bankless_file_records_only_to_backed_vrom_banks() {
        let mut db = FactDb::new();
        let mapping = db.insert(Fact::RomMapping {
            bank: "overlay".into(),
            rom_space: RomAddressSpace::Virtual,
            rom_start: 0x1100,
            rom_end: 0x1200,
            va_start: 0x8010_0000,
            va_end: 0x8010_0100,
        });
        db.conclude("bank:overlay", ProofState::Proven, vec![mapping], "mapping")
            .unwrap();
        let shared_mapping = db.insert(Fact::RomMapping {
            bank: "shared_overlay".into(),
            rom_space: RomAddressSpace::Virtual,
            rom_start: 0x1180,
            rom_end: 0x11c0,
            va_start: 0x8020_0000,
            va_end: 0x8020_0040,
        });
        db.conclude(
            "bank:shared_overlay",
            ProofState::Proven,
            vec![shared_mapping],
            "mapping",
        )
        .unwrap();
        let candidate_mapping = db.insert(Fact::RomMapping {
            bank: "candidate_overlay".into(),
            rom_space: RomAddressSpace::Virtual,
            rom_start: 0x1100,
            rom_end: 0x1200,
            va_start: 0x8030_0000,
            va_end: 0x8030_0100,
        });
        db.conclude(
            "bank:candidate_overlay",
            ProofState::Candidate,
            vec![candidate_mapping],
            "candidate",
        )
        .unwrap();
        let covering = db.insert(Fact::LoadImageTableRecord {
            table: "files".into(),
            bank: None,
            table_space: RomAddressSpace::Physical,
            table_offset: 0x100,
            index: 0,
            source_space: MappingAddressSpace::VirtualRom,
            source_start: 0x1000,
            source_end: 0x1300,
            destination_space: MappingAddressSpace::PhysicalRom,
            destination_start: 0x2000,
            destination_end: 0x2300,
        });
        let covering_subject = load_image_table_record_subject("files", 0);
        db.conclude(
            &covering_subject,
            ProofState::Proven,
            vec![covering],
            "file",
        )
        .unwrap();
        let unrelated = db.insert(Fact::LoadImageTableRecord {
            table: "files".into(),
            bank: None,
            table_space: RomAddressSpace::Physical,
            table_offset: 0x100,
            index: 1,
            source_space: MappingAddressSpace::VirtualRom,
            source_start: 0x3000,
            source_end: 0x3100,
            destination_space: MappingAddressSpace::PhysicalRom,
            destination_start: 0x4000,
            destination_end: 0x4100,
        });
        let unrelated_subject = load_image_table_record_subject("files", 1);
        db.conclude(
            &unrelated_subject,
            ProofState::Proven,
            vec![unrelated],
            "file",
        )
        .unwrap();
        let truly_global = db.insert(Fact::LoadImageTableRecord {
            table: "global".into(),
            bank: None,
            table_space: RomAddressSpace::Physical,
            table_offset: 0x200,
            index: 0,
            source_space: MappingAddressSpace::PhysicalRom,
            source_start: 0x5000,
            source_end: 0x5100,
            destination_space: MappingAddressSpace::PhysicalRom,
            destination_start: 0x6000,
            destination_end: 0x6100,
        });
        let global_subject = load_image_table_record_subject("global", 0);
        db.conclude(
            &global_subject,
            ProofState::Open,
            vec![truly_global],
            "global",
        )
        .unwrap();

        let index = FactProjectionIndex::new(&db).unwrap();
        let overlay = index.project("overlay");
        assert!(overlay.conclusion(&covering_subject).is_some());
        assert!(overlay.conclusion(&unrelated_subject).is_none());
        assert!(overlay.conclusion(&global_subject).is_some());
        assert!(overlay.facts().iter().any(|fact| matches!(
            fact,
            Fact::LoadImageTableRecord { table, index: 0, .. } if table == "files"
        )));
        assert!(!overlay.facts().iter().any(|fact| matches!(
            fact,
            Fact::LoadImageTableRecord { table, index: 1, .. } if table == "files"
        )));

        let physical = index.project("physical");
        assert!(physical.conclusion(&covering_subject).is_none());
        assert!(physical.conclusion(&unrelated_subject).is_none());
        assert!(physical.conclusion(&global_subject).is_some());
        assert!(index
            .project("shared_overlay")
            .conclusion(&covering_subject)
            .is_some());
        assert!(index
            .project("candidate_overlay")
            .conclusion(&covering_subject)
            .is_none());
    }

    #[test]
    fn projection_routes_virtual_source_backing_to_proven_evaluated_image() {
        let mut db = FactDb::new();
        let mut receipt = evaluated_receipt();
        receipt.source.rom_space = RomAddressSpace::Virtual;
        receipt.source.rom_start = 0x7100;
        receipt.source.rom_end = 0x7180;
        let evaluated = db.insert(Fact::EvaluatedImage {
            bank: "materialized".into(),
            va_start: 0x8040_0000,
            va_end: 0x8040_0008,
            receipt: receipt.clone(),
        });
        db.conclude(
            "bank:materialized",
            ProofState::Proven,
            vec![evaluated],
            "test full proof",
        )
        .unwrap();
        let candidate = db.insert(Fact::EvaluatedImage {
            bank: "candidate_materialized".into(),
            va_start: 0x8050_0000,
            va_end: 0x8050_0008,
            receipt,
        });
        db.conclude(
            "bank:candidate_materialized",
            ProofState::Supported,
            vec![candidate],
            "candidate evaluation only",
        )
        .unwrap();
        let backing = db.insert(Fact::LoadImageTableRecord {
            table: "files".into(),
            bank: None,
            table_space: RomAddressSpace::Physical,
            table_offset: 0x100,
            index: 7,
            source_space: MappingAddressSpace::VirtualRom,
            source_start: 0x7000,
            source_end: 0x7200,
            destination_space: MappingAddressSpace::PhysicalRom,
            destination_start: 0x9000,
            destination_end: 0x9200,
        });
        let backing_subject = load_image_table_record_subject("files", 7);
        db.conclude(&backing_subject, ProofState::Proven, vec![backing], "file")
            .unwrap();

        let index = FactProjectionIndex::new(&db).unwrap();
        let projected = index.project("materialized");
        assert!(projected.conclusion(&backing_subject).is_some());
        assert!(projected.facts().iter().any(|fact| matches!(
            fact,
            Fact::LoadImageTableRecord { table, index: 7, .. } if table == "files"
        )));
        assert!(index
            .project("candidate_materialized")
            .conclusion(&backing_subject)
            .is_none());
    }

    #[test]
    fn projection_rejects_mismatched_and_unknown_owned_conclusions() {
        let target = BankAddr::new("actual", 0x8010_0000);
        let mut mismatched = FactDb::new();
        let claim = mismatched.insert(Fact::FunctionEntryClaim {
            target,
            detector: CandidateDetector::JalTarget,
            evidence: FunctionEntryEvidence::DirectJal {
                call_site: BankAddr::new("source", 0x8000_0000),
            },
            proposed_state: ProofState::Proven,
        });
        mismatched
            .conclude(
                function_entry_subject(&BankAddr::new("claimed", 0x8010_0000)),
                ProofState::Proven,
                vec![claim],
                "corrupt",
            )
            .unwrap();
        assert!(matches!(
            FactProjectionIndex::new(&mismatched),
            Err(FactProjectionError::ConclusionOwnerMismatch { .. })
        ));

        let mut wrong_address = FactDb::new();
        let target = BankAddr::new("bank", 0x8010_0000);
        let claim = wrong_address.insert(Fact::FunctionEntryClaim {
            target: target.clone(),
            detector: CandidateDetector::JalTarget,
            evidence: FunctionEntryEvidence::DirectJal {
                call_site: BankAddr::new("source", 0x8000_0000),
            },
            proposed_state: ProofState::Proven,
        });
        wrong_address
            .conclude(
                function_entry_subject(&BankAddr::new("bank", target.pc + 4)),
                ProofState::Proven,
                vec![claim],
                "wrong address",
            )
            .unwrap();
        assert!(matches!(
            FactProjectionIndex::new(&wrong_address),
            Err(FactProjectionError::CanonicalConclusionMismatch { .. })
        ));

        let mut malformed = FactDb::new();
        let claim = malformed.insert(Fact::FunctionEntryClaim {
            target,
            detector: CandidateDetector::JalTarget,
            evidence: FunctionEntryEvidence::DirectJal {
                call_site: BankAddr::new("source", 0x8000_0000),
            },
            proposed_state: ProofState::Proven,
        });
        malformed
            .conclude(
                "fn:bank:0xnot-an-address",
                ProofState::Proven,
                vec![claim],
                "malformed",
            )
            .unwrap();
        assert!(matches!(
            FactProjectionIndex::new(&malformed),
            Err(FactProjectionError::CanonicalConclusionMismatch { .. })
        ));

        let mut unrelated_only = FactDb::new();
        let unrelated = unrelated_only.insert(Fact::BlockStart {
            bank: "bank".into(),
            pc: 0x8010_0000,
        });
        unrelated_only
            .conclude(
                "fn:bank:0x80100000",
                ProofState::Proven,
                vec![unrelated],
                "unrelated",
            )
            .unwrap();
        assert!(matches!(
            FactProjectionIndex::new(&unrelated_only),
            Err(FactProjectionError::MissingCanonicalConclusionClaim { .. })
        ));

        let mut unknown = FactDb::new();
        let fact = unknown.insert(Fact::BlockStart {
            bank: "bank".into(),
            pc: 0x8000_0000,
        });
        unknown
            .conclude("caller-authored", ProofState::Proven, vec![fact], "unknown")
            .unwrap();
        assert!(matches!(
            FactProjectionIndex::new(&unknown),
            Err(FactProjectionError::UnknownConclusionOwner { .. })
        ));
    }

    #[test]
    fn projection_rejects_proven_owned_empty_and_scopes_open_diagnostics() {
        let mut owned = FactDb::new();
        owned
            .conclude(
                "fn:bank:0x80100000",
                ProofState::Proven,
                vec![],
                "missing claim",
            )
            .unwrap();
        assert!(matches!(
            FactProjectionIndex::new(&owned),
            Err(FactProjectionError::MissingCanonicalConclusionClaim { .. })
        ));

        let mut open_owned = FactDb::new();
        open_owned
            .conclude("bank:a", ProofState::Open, vec![], "no record")
            .unwrap();
        let index = FactProjectionIndex::new(&open_owned).unwrap();
        assert!(index.project("a").conclusion("bank:a").is_some());
        assert!(index.project("b").conclusion("bank:a").is_none());

        let mut unscoped = FactDb::new();
        unscoped
            .conclude("analysis-frontier", ProofState::Open, vec![], "open")
            .unwrap();
        let index = FactProjectionIndex::new(&unscoped).unwrap();
        for bank in ["a", "b"] {
            assert!(index
                .project(bank)
                .conclusion("analysis-frontier")
                .is_some());
        }
    }

    #[test]
    fn projection_semantics_match_unprojected_bank_without_aggregate_siblings() {
        let mut db = FactDb::new();
        let mapping_a = db.insert(Fact::RomMapping {
            bank: "a".into(),
            rom_space: RomAddressSpace::Virtual,
            rom_start: 0x1000,
            rom_end: 0x1100,
            va_start: 0x8010_0000,
            va_end: 0x8010_0100,
        });
        db.conclude("bank:a", ProofState::Proven, vec![mapping_a], "mapping")
            .unwrap();
        let mapping_b = db.insert(Fact::RomMapping {
            bank: "b".into(),
            rom_space: RomAddressSpace::Virtual,
            rom_start: 0x1080,
            rom_end: 0x1100,
            va_start: 0x8020_0000,
            va_end: 0x8020_0080,
        });
        db.conclude("bank:b", ProofState::Proven, vec![mapping_b], "mapping")
            .unwrap();
        let executable = db.insert(Fact::ExecutableRange {
            bank: "a".into(),
            va_start: 0x8010_0000,
            va_end: 0x8010_0100,
        });
        db.conclude(
            executable_range_subject("a", 0x8010_0000, 0x8010_0100),
            ProofState::Proven,
            vec![executable],
            "executable",
        )
        .unwrap();
        let entry = BankAddr::new("a", 0x8010_0000);
        let claim = db.insert(Fact::FunctionEntryClaim {
            target: entry.clone(),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        db.conclude(
            function_entry_subject(&entry),
            ProofState::Proven,
            vec![claim, claim],
            "entry",
        )
        .unwrap();
        let shared_file = db.insert(Fact::LoadImageTableRecord {
            table: "files".into(),
            bank: None,
            table_space: RomAddressSpace::Physical,
            table_offset: 0,
            index: 0,
            source_space: MappingAddressSpace::VirtualRom,
            source_start: 0x1000,
            source_end: 0x1100,
            destination_space: MappingAddressSpace::PhysicalRom,
            destination_start: 0x2000,
            destination_end: 0x2100,
        });
        let shared_subject = load_image_table_record_subject("files", 0);
        db.conclude(
            &shared_subject,
            ProofState::Proven,
            vec![shared_file],
            "file",
        )
        .unwrap();
        db.conclude(
            "load-image-table:files",
            ProofState::Proven,
            vec![mapping_a, mapping_b, shared_file],
            "aggregate",
        )
        .unwrap();
        db.conclude("zero", ProofState::Open, vec![], "unscoped")
            .unwrap();

        let projected = FactProjectionIndex::new(&db).unwrap().project("a");
        let unprojected_mappings = db
            .proven_rom_mappings()
            .into_iter()
            .filter_map(|fact| match fact {
                Fact::RomMapping { bank, .. } if bank == "a" => Some(bank.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let projected_mappings = projected
            .proven_rom_mappings()
            .into_iter()
            .filter_map(|fact| match fact {
                Fact::RomMapping { bank, .. } => Some(bank.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(projected_mappings, unprojected_mappings);
        assert_eq!(
            projected.proven_executable_ranges("a"),
            db.proven_executable_ranges("a")
        );
        assert_eq!(
            projected.proven_function_entries("a"),
            db.proven_function_entries("a")
        );
        assert_eq!(
            projected.proven_hardware_function_entries("a"),
            db.proven_hardware_function_entries("a")
        );
        assert!(projected.conclusion(&shared_subject).is_some());
        assert!(projected.conclusion("load-image-table:files").is_none());
        assert!(projected.conclusion("zero").is_some());
        assert_eq!(
            projected
                .conclusion(&function_entry_subject(&entry))
                .unwrap()
                .justified_by,
            vec![2, 2]
        );
        assert!(!projected
            .facts()
            .iter()
            .any(|fact| matches!(fact, Fact::RomMapping { bank, .. } if bank == "b")));
    }

    #[test]
    fn projection_rejects_dangling_justification() {
        let mut db = FactDb::new();
        db.conclude("bad", ProofState::Open, vec![9], "bad")
            .unwrap();
        assert_eq!(
            FactProjectionIndex::new(&db).unwrap_err(),
            FactProjectionError::DanglingJustification {
                subject: "bad".into(),
                fact_index: 9,
                fact_count: 0,
            }
        );
    }

    #[test]
    fn insert_is_append_only_and_indices_are_stable() {
        let mut db = FactDb::new();
        let i0 = db.insert(Fact::BlockStart {
            bank: "boot".into(),
            pc: 0x8000_0400,
        });
        let i1 = db.insert(Fact::BlockStart {
            bank: "boot".into(),
            pc: 0x8000_0410,
        });
        assert_eq!(i0, 0);
        assert_eq!(i1, 1);
        assert_eq!(db.facts().len(), 2);
    }

    #[test]
    fn conclude_allows_strengthening_candidate_to_proven() {
        let mut db = FactDb::new();
        let f = db.insert(Fact::BlockStart {
            bank: "boot".into(),
            pc: 0x8000_0400,
        });
        db.conclude(
            "fn:boot:0x80000400",
            ProofState::Candidate,
            vec![f],
            "heuristic",
        )
        .unwrap();
        db.conclude(
            "fn:boot:0x80000400",
            ProofState::Proven,
            vec![f],
            "direct_call_closure",
        )
        .unwrap();
        assert_eq!(
            db.conclusion("fn:boot:0x80000400").unwrap().state,
            ProofState::Proven
        );
    }

    #[test]
    fn conclude_refuses_to_downgrade_a_proven_fact() {
        let mut db = FactDb::new();
        let f = db.insert(Fact::BlockStart {
            bank: "boot".into(),
            pc: 0x8000_0400,
        });
        db.conclude(
            "fn:boot:0x80000400",
            ProofState::Proven,
            vec![f],
            "direct_call_closure",
        )
        .unwrap();
        let err = db
            .conclude(
                "fn:boot:0x80000400",
                ProofState::Candidate,
                vec![f],
                "later_heuristic",
            )
            .unwrap_err();
        assert_eq!(err.existing, ProofState::Proven);
        assert_eq!(err.attempted, ProofState::Candidate);
        // The conclusion must be unchanged after the refused attempt.
        assert_eq!(
            db.conclusion("fn:boot:0x80000400").unwrap().state,
            ProofState::Proven
        );
    }

    #[test]
    fn conclude_surfaces_a_conflict_with_proven_evidence() {
        let mut db = FactDb::new();
        let f = db.insert(Fact::BlockStart {
            bank: "boot".into(),
            pc: 0x8000_0400,
        });
        db.conclude("x", ProofState::Proven, vec![f], "proof")
            .unwrap();
        db.conclude("x", ProofState::Conflict, vec![f], "contradiction")
            .unwrap();
        assert_eq!(db.conclusion("x").unwrap().state, ProofState::Conflict);
    }

    #[test]
    fn table_entries_and_proven_function_roots_remain_bank_qualified() {
        let mut db = FactDb::new();
        let table = BankAddr::new("boot", 0x8000_1000);
        let target = BankAddr::new("overlay", 0x8010_0040);
        db.record_table_entry(
            table.clone(),
            3,
            target.clone(),
            ProofState::Proven,
            "proven_vector",
        )
        .unwrap();
        assert_eq!(
            db.conclusion(&table_entry_subject(&table, 3))
                .unwrap()
                .state,
            ProofState::Proven
        );

        let claim = db.insert(Fact::FunctionEntryClaim {
            target: target.clone(),
            detector: CandidateDetector::TableDerived,
            evidence: FunctionEntryEvidence::TableEntry { table, index: 3 },
            proposed_state: ProofState::Proven,
        });
        db.conclude(
            function_entry_subject(&target),
            ProofState::Proven,
            vec![claim],
            "table_entry_merge",
        )
        .unwrap();
        assert_eq!(db.proven_function_entries("overlay"), vec![0x8010_0040]);
        assert!(db.proven_function_entries("boot").is_empty());
    }

    #[test]
    fn inductive_authority_roots_include_only_proven_hardware_claims() {
        let mut db = FactDb::new();
        let hardware = BankAddr::new("boot", 0x8000_0400);
        let hardware_claim = db.insert(Fact::FunctionEntryClaim {
            target: hardware.clone(),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        db.conclude(
            function_entry_subject(&hardware),
            ProofState::Proven,
            vec![hardware_claim],
            "hardware entry",
        )
        .unwrap();

        let table_target = BankAddr::new("boot", 0x8000_0800);
        let table_claim = db.insert(Fact::FunctionEntryClaim {
            target: table_target.clone(),
            detector: CandidateDetector::TableDerived,
            evidence: FunctionEntryEvidence::TableEntry {
                table: BankAddr::new("boot", 0x8000_1000),
                index: 0,
            },
            proposed_state: ProofState::Proven,
        });
        db.conclude(
            function_entry_subject(&table_target),
            ProofState::Proven,
            vec![table_claim],
            "table entry",
        )
        .unwrap();

        assert_eq!(
            db.proven_function_entries("boot"),
            vec![0x8000_0400, 0x8000_0800]
        );
        assert_eq!(
            db.proven_hardware_function_entries("boot"),
            vec![0x8000_0400]
        );
        assert!(db.proven_hardware_function_entries("overlay").is_empty());
    }

    #[test]
    fn conclude_allows_proven_to_proven_reconfirmation() {
        let mut db = FactDb::new();
        let f = db.insert(Fact::BlockStart {
            bank: "boot".into(),
            pc: 0x8000_0400,
        });
        db.conclude("x", ProofState::Proven, vec![f], "rule_a")
            .unwrap();
        db.conclude("x", ProofState::Proven, vec![f], "rule_b")
            .unwrap();
        assert_eq!(db.conclusion("x").unwrap().state, ProofState::Proven);
    }

    #[test]
    fn conclude_allows_candidate_to_rejected_on_contradiction() {
        let mut db = FactDb::new();
        let f = db.insert(Fact::BlockStart {
            bank: "boot".into(),
            pc: 0x8000_0400,
        });
        db.conclude("x", ProofState::Candidate, vec![f], "heuristic")
            .unwrap();
        db.conclude(
            "x",
            ProofState::Rejected,
            vec![f],
            "contradicted_by_data_write",
        )
        .unwrap();
        assert_eq!(db.conclusion("x").unwrap().state, ProofState::Rejected);
    }

    #[test]
    fn proven_rom_mappings_filters_by_conclusion_not_presence() {
        let mut db = FactDb::new();
        let f0 = db.insert(Fact::RomMapping {
            bank: "boot".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x2000,
            va_start: 0x8000_0400,
            va_end: 0x8000_1400,
        });
        let f1 = db.insert(Fact::RomMapping {
            bank: "overlay_1".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x3000,
            rom_end: 0x4000,
            va_start: 0x8010_0000,
            va_end: 0x8010_1000,
        });
        db.conclude("bank:boot", ProofState::Proven, vec![f0], "boot_copy")
            .unwrap();
        db.conclude(
            "bank:overlay_1",
            ProofState::Candidate,
            vec![f1],
            "heuristic",
        )
        .unwrap();

        let proven = db.proven_rom_mappings();
        assert_eq!(proven.len(), 1);
        assert!(matches!(proven[0], Fact::RomMapping { bank, .. } if bank == "boot"));
    }

    #[test]
    fn evaluated_image_receipt_identity_is_stable_content_only() {
        let receipt = evaluated_receipt();
        let digest = evaluated_image_receipt_sha256_v1(&receipt);
        assert_eq!(
            digest,
            "b8d111b46163af2978271f8f66513133a7b3bd3e78eef308c601dbf2b25111d5"
        );
        assert_eq!(digest, evaluated_image_receipt_sha256_v1(&receipt));

        let wire = serde_json::to_value(&receipt).unwrap();
        assert!(wire.get("bytes").is_none());
        assert!(wire["streams"][0].get("bytes").is_none());
        assert!(wire["trailing_suffix"].get("bytes").is_none());

        let mut changed = receipt;
        changed.trailing_suffix.len += 1;
        assert_ne!(digest, evaluated_image_receipt_sha256_v1(&changed));
    }

    #[test]
    fn evaluated_image_1173_receipt_has_distinct_stable_identity() {
        let mut receipt = evaluated_receipt();
        receipt.evaluator =
            MaterializationEvaluatorV1::HeaderedRawDeflate1173SequenceV1 { stream_count: 1 };

        assert_eq!(
            evaluated_image_receipt_sha256_v1(&receipt),
            "3bda2c534cdefe150c9c5406a6d983891708597d4e736c95de580c5bd9300f77"
        );
        assert_eq!(
            serde_json::to_value(&receipt).unwrap()["evaluator"]["kind"],
            "headered_raw_deflate_1173_sequence_v1"
        );
    }

    #[test]
    fn deterministic_boot_capture_v1_and_v2_evaluators_have_disjoint_identities() {
        use crate::boot_capture::{BootCaptureViCadenceV2, BootInputScheduleV1, RspLaunchPolicyV1};

        let mut v1_receipt = evaluated_receipt();
        v1_receipt.evaluator = MaterializationEvaluatorV1::DeterministicBootCaptureV1 {
            instruction_budget: 20_000_000,
            rsp_launch_policy: RspLaunchPolicyV1::CompleteModeledTasks,
            physical_start: 0x0020_0000,
            byte_len: 0x100,
            generation: 0,
        };
        let mut v2_receipt = evaluated_receipt();
        v2_receipt.evaluator = MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
            instruction_budget: 20_000_000,
            rsp_launch_policy: RspLaunchPolicyV1::CompleteModeledTasks,
            input_schedule: BootInputScheduleV1::TitleAdvanceV1,
            vi_cadence: BootCaptureViCadenceV2::Legacy33600,
            physical_start: 0x0020_0000,
            byte_len: 0x100,
            generation: 0,
        };
        let mut v2_neutral = v2_receipt.clone();
        v2_neutral.evaluator = MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
            instruction_budget: 20_000_000,
            rsp_launch_policy: RspLaunchPolicyV1::CompleteModeledTasks,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: BootCaptureViCadenceV2::Legacy33600,
            physical_start: 0x0020_0000,
            byte_len: 0x100,
            generation: 0,
        };

        let d_v1 = evaluated_image_receipt_sha256_v1(&v1_receipt);
        let d_v2 = evaluated_image_receipt_sha256_v1(&v2_receipt);
        let d_v2_neutral = evaluated_image_receipt_sha256_v1(&v2_neutral);
        assert_ne!(d_v1, d_v2, "V1 and V2 evaluators must never collide");
        assert_ne!(
            d_v1, d_v2_neutral,
            "V2 domain tag must be disjoint from V1 even for identical geometry"
        );
        assert_ne!(d_v2, d_v2_neutral);
        assert_eq!(
            serde_json::to_value(&v2_receipt).unwrap()["evaluator"]["kind"],
            "deterministic_boot_capture_v2"
        );
        assert_eq!(
            serde_json::to_value(&v2_receipt).unwrap()["evaluator"]["input_schedule"],
            "title_advance_v1"
        );

        // The legacy-cadence identity is the one W6 shipped, and a legacy
        // evaluator serializes without the field.
        assert_eq!(
            d_v2,
            "4b8e7be7da02bab991c5e501f8bc251e868ec066a2e1b9edf8a1097884e83cca"
        );
        let legacy_wire = serde_json::to_value(&v2_receipt).unwrap();
        assert!(legacy_wire["evaluator"].get("vi_cadence").is_none());
        assert_eq!(
            serde_json::from_value::<EvaluatedImageReceiptV1>(legacy_wire).unwrap(),
            v2_receipt
        );

        let with_cadence = |base: &EvaluatedImageReceiptV1| {
            let mut receipt = base.clone();
            let MaterializationEvaluatorV1::DeterministicBootCaptureV2 { vi_cadence, .. } =
                &mut receipt.evaluator
            else {
                unreachable!("fixture is a V2 evaluator");
            };
            *vi_cadence = BootCaptureViCadenceV2::Realistic250k;
            receipt
        };
        let realistic = with_cadence(&v2_receipt);
        let realistic_neutral = with_cadence(&v2_neutral);
        let mut asynchronous = v2_receipt.clone();
        let MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
            rsp_launch_policy, ..
        } = &mut asynchronous.evaluator
        else {
            unreachable!()
        };
        *rsp_launch_policy = RspLaunchPolicyV1::AsyncGraphicsV1;
        let mut analog = v2_receipt.clone();
        let MaterializationEvaluatorV1::DeterministicBootCaptureV2 { input_schedule, .. } =
            &mut analog.evaluator
        else {
            unreachable!()
        };
        *input_schedule = BootInputScheduleV1::AnalogMenuV1;
        assert_eq!(input_schedule.identity_tag(), 4);
        let mut rnc = evaluated_receipt();
        rnc.evaluator = MaterializationEvaluatorV1::RncMethod1V1;
        let invalid_async_v1 = |generation| {
            let mut receipt = evaluated_receipt();
            receipt.evaluator = MaterializationEvaluatorV1::DeterministicBootCaptureV1 {
                instruction_budget: 20_000_000,
                rsp_launch_policy: RspLaunchPolicyV1::AsyncGraphicsV1,
                physical_start: 0x0020_0000,
                byte_len: 0x100,
                generation,
            };
            evaluated_image_receipt_sha256_v1(&receipt)
        };
        // Different payload lengths can conceal a reused domain tag.
        let d_rnc = evaluated_image_receipt_sha256_v1(&rnc);
        let d_async_zero = invalid_async_v1(0);
        let d_async_later = invalid_async_v1(1);
        assert_eq!(
            d_rnc,
            "d57a519091b7740a88d9726638a309da87036d394d72e1b27796ff8e51c2dcbd"
        );
        assert_eq!(
            d_async_zero,
            "b9bbdd85be02a29d118cecbd777bfb0fdc0ee6e8236849b54718034859e80513"
        );
        assert_eq!(
            d_async_later,
            "33355de739efe1a93b99c60bd192e880b9e44546ede7403eef9f420ffdb3e515"
        );
        let digests = [
            d_rnc,
            d_async_zero,
            d_async_later,
            d_v1,
            d_v2,
            d_v2_neutral,
            evaluated_image_receipt_sha256_v1(&realistic),
            evaluated_image_receipt_sha256_v1(&realistic_neutral),
            evaluated_image_receipt_sha256_v1(&asynchronous),
            evaluated_image_receipt_sha256_v1(&analog),
        ];
        let distinct: std::collections::BTreeSet<_> = digests.iter().collect();
        assert_eq!(distinct.len(), digests.len(), "capture parameters must bind identity");
        let realistic_wire = serde_json::to_value(&realistic_neutral).unwrap();
        assert_eq!(realistic_wire["evaluator"]["vi_cadence"], "realistic250k");
        assert_eq!(
            serde_json::from_value::<EvaluatedImageReceiptV1>(realistic_wire).unwrap(),
            realistic_neutral
        );
    }

    #[test]
    fn proven_bank_images_preserve_typed_backing_and_proof_gate() {
        let mut db = FactDb::new();
        let affine = db.insert(Fact::RomMapping {
            bank: "affine".into(),
            rom_space: RomAddressSpace::Virtual,
            rom_start: 0x1000,
            rom_end: 0x1010,
            va_start: 0x8010_0000,
            va_end: 0x8010_0010,
        });
        let supported = db.insert(Fact::EvaluatedImage {
            bank: "supported".into(),
            va_start: 0x8020_0000,
            va_end: 0x8020_0008,
            receipt: evaluated_receipt(),
        });
        let receipt = evaluated_receipt();
        let materialized_digest = evaluated_image_receipt_sha256_v1(&receipt);
        let materialized = db.insert(Fact::EvaluatedImage {
            bank: "materialized".into(),
            va_start: 0x8030_0000,
            va_end: 0x8030_0008,
            receipt,
        });
        db.conclude("bank:affine", ProofState::Proven, vec![affine], "test")
            .unwrap();
        db.conclude(
            "bank:supported",
            ProofState::Supported,
            vec![supported],
            "candidate evaluation only",
        )
        .unwrap();
        db.conclude(
            "bank:materialized",
            ProofState::Proven,
            vec![materialized],
            "test full proof",
        )
        .unwrap();

        assert_eq!(db.proven_rom_mappings().len(), 1);
        assert_eq!(
            db.proven_bank_images(),
            vec![
                ProvenBankImageV1 {
                    bank: "affine".into(),
                    va_start: 0x8010_0000,
                    va_end: 0x8010_0010,
                    backing: BankBackingV1::RomAffine {
                        rom_space: RomAddressSpace::Virtual,
                        rom_start: 0x1000,
                        rom_end: 0x1010,
                    },
                },
                ProvenBankImageV1 {
                    bank: "materialized".into(),
                    va_start: 0x8030_0000,
                    va_end: 0x8030_0008,
                    backing: BankBackingV1::Materialized {
                        receipt_sha256: materialized_digest,
                        output_len: 8,
                    },
                },
            ]
        );
    }

    #[test]
    fn projection_retains_evaluated_image_canonical_bank_authority() {
        let mut db = FactDb::new();
        let fact = db.insert(Fact::EvaluatedImage {
            bank: "materialized".into(),
            va_start: 0x8030_0000,
            va_end: 0x8030_0008,
            receipt: evaluated_receipt(),
        });
        db.conclude(
            "bank:materialized",
            ProofState::Proven,
            vec![fact],
            "test full proof",
        )
        .unwrap();

        let projection = FactProjectionIndex::new(&db).unwrap();
        let projected = projection.project("materialized");
        assert!(matches!(
            projected.facts(),
            [Fact::EvaluatedImage { bank, .. }] if bank == "materialized"
        ));
        assert_eq!(projected.proven_bank_images(), db.proven_bank_images());
    }

    #[test]
    fn proven_bank_images_retain_same_bank_backing_ambiguity() {
        let mut db = FactDb::new();
        let affine = db.insert(Fact::RomMapping {
            bank: "ambiguous".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x1008,
            va_start: 0x8040_0000,
            va_end: 0x8040_0008,
        });
        let evaluated = db.insert(Fact::EvaluatedImage {
            bank: "ambiguous".into(),
            va_start: 0x8040_0000,
            va_end: 0x8040_0008,
            receipt: evaluated_receipt(),
        });
        db.conclude(
            "bank:ambiguous",
            ProofState::Proven,
            vec![affine, evaluated],
            "test competing proven evidence",
        )
        .unwrap();

        let images = db.proven_bank_images();
        assert_eq!(images.len(), 2);
        assert!(matches!(images[0].backing, BankBackingV1::RomAffine { .. }));
        assert!(matches!(
            images[1].backing,
            BankBackingV1::Materialized { .. }
        ));
    }

    #[test]
    fn uncited_same_bank_candidate_does_not_inherit_bank_authority() {
        let mut db = FactDb::new();
        let affine = db.insert(Fact::RomMapping {
            bank: "bank".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x1008,
            va_start: 0x8040_0000,
            va_end: 0x8040_0008,
        });
        db.insert(Fact::EvaluatedImage {
            bank: "bank".into(),
            va_start: 0x8040_0000,
            va_end: 0x8040_0008,
            receipt: evaluated_receipt(),
        });
        db.conclude(
            "bank:bank",
            ProofState::Proven,
            vec![affine],
            "only the affine image is proven",
        )
        .unwrap();

        assert_eq!(db.proven_bank_images().len(), 1);
        assert!(matches!(
            db.resolve_proven_bank_backing_span("bank", 0x8040_0000, 0x8040_0008),
            BankBackingSpanResolutionV1::Unique(BankBackingSpanV1::RomAffine { .. })
        ));
    }

    /// `BankId` replaced a plain `String` field. Every persisted artifact --
    /// facts JSON, snapshot workspaces, answer keys -- must be byte-identical
    /// across that change, so the wire form is pinned here as the bare string
    /// it always was, and a serialized `BankAddr` must still be exactly the
    /// two-field object it was before.
    #[test]
    fn bank_id_wire_form_is_the_bare_string() {
        let addr = BankAddr::new("R3", 0x8004_0000);
        assert_eq!(
            serde_json::to_string(&addr).unwrap(),
            r#"{"bank":"R3","pc":2147745792}"#
        );
        assert_eq!(serde_json::to_string(&addr.bank).unwrap(), r#""R3""#);

        let decoded: BankAddr = serde_json::from_str(r#"{"bank":"R3","pc":2147745792}"#).unwrap();
        assert_eq!(decoded, addr);
        assert_eq!(decoded.bank.as_str(), "R3");
    }

    /// Deserialization runs the same validator as construction, so a
    /// malformed name in a stored artifact fails where it is read rather
    /// than becoming an identity key nothing will ever match.
    #[test]
    fn bank_id_rejects_malformed_names() {
        assert!(serde_json::from_str::<BankAddr>(r#"{"bank":"R 3","pc":0}"#).is_err());
        assert!(serde_json::from_str::<BankAddr>(r#"{"bank":"","pc":0}"#).is_err());
    }

    #[test]
    fn materialized_backing_span_wire_has_no_rom_coordinates() {
        let span = BankBackingSpanV1::Materialized {
            receipt_sha256: "55".repeat(32),
            output_start: 4,
            output_end: 12,
        };
        let wire = serde_json::to_value(span).unwrap();
        assert_eq!(wire["kind"], "materialized");
        assert!(wire.get("rom_start").is_none());
        assert!(wire.get("rom_end").is_none());
        assert_eq!(wire["output_start"], 4);
        assert_eq!(wire["output_end"], 12);
    }

    #[test]
    fn backing_span_resolves_physical_and_virtual_affine_offsets() {
        for (bank, rom_space) in [
            ("physical", RomAddressSpace::Physical),
            ("virtual", RomAddressSpace::Virtual),
        ] {
            let mut db = FactDb::new();
            let fact = db.insert(Fact::RomMapping {
                bank: bank.into(),
                rom_space,
                rom_start: 0x1200,
                rom_end: 0x1240,
                va_start: 0x8000_1000,
                va_end: 0x8000_1040,
            });
            prove_bank(&mut db, bank, vec![fact]);

            assert_eq!(
                db.resolve_proven_bank_backing_span(bank, 0x8000_100c, 0x8000_1024),
                BankBackingSpanResolutionV1::Unique(BankBackingSpanV1::RomAffine {
                    rom_space,
                    rom_start: 0x120c,
                    rom_end: 0x1224,
                })
            );
        }
    }

    #[test]
    fn backing_span_excludes_affine_bss() {
        let mut db = FactDb::new();
        let fact = db.insert(Fact::RomMapping {
            bank: "bss".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x2000,
            rom_end: 0x2020,
            va_start: 0x8010_0000,
            va_end: 0x8010_0040,
        });
        prove_bank(&mut db, "bss", vec![fact]);

        assert_eq!(
            db.resolve_proven_bank_backing_span("bss", 0x8010_001c, 0x8010_0024),
            BankBackingSpanResolutionV1::Missing
        );
        assert_eq!(
            db.resolve_proven_bank_backing_span("bss", 0x8010_0020, 0x8010_0024),
            BankBackingSpanResolutionV1::Missing
        );
    }

    #[test]
    fn backing_span_resolves_materialized_offsets() {
        let mut db = FactDb::new();
        let receipt = evaluated_receipt();
        let digest = evaluated_image_receipt_sha256_v1(&receipt);
        let fact = db.insert(Fact::EvaluatedImage {
            bank: "materialized".into(),
            va_start: 0x8020_0000,
            va_end: 0x8020_0008,
            receipt,
        });
        prove_bank(&mut db, "materialized", vec![fact]);

        assert_eq!(
            db.resolve_proven_bank_backing_span("materialized", 0x8020_0002, 0x8020_0007),
            BankBackingSpanResolutionV1::Unique(BankBackingSpanV1::Materialized {
                receipt_sha256: digest,
                output_start: 2,
                output_end: 7,
            })
        );
    }

    #[test]
    fn backing_span_excludes_supported_images() {
        let mut db = FactDb::new();
        let fact = db.insert(Fact::EvaluatedImage {
            bank: "supported".into(),
            va_start: 0x8030_0000,
            va_end: 0x8030_0008,
            receipt: evaluated_receipt(),
        });
        db.conclude(
            "bank:supported",
            ProofState::Supported,
            vec![fact],
            "test candidate",
        )
        .unwrap();

        assert_eq!(
            db.resolve_proven_bank_backing_span("supported", 0x8030_0000, 0x8030_0004),
            BankBackingSpanResolutionV1::Missing
        );
    }

    #[test]
    fn backing_span_collapses_exact_duplicate_images() {
        let mut db = FactDb::new();
        let mapping = Fact::RomMapping {
            bank: "duplicate".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x3000,
            rom_end: 0x3010,
            va_start: 0x8040_0000,
            va_end: 0x8040_0010,
        };
        let first = db.insert(mapping.clone());
        let second = db.insert(mapping);
        prove_bank(&mut db, "duplicate", vec![first, second]);

        assert_eq!(
            db.resolve_proven_bank_backing_span("duplicate", 0x8040_0004, 0x8040_0008),
            BankBackingSpanResolutionV1::Unique(BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x3004,
                rom_end: 0x3008,
            })
        );
    }

    #[test]
    fn backing_span_rejects_distinct_receipt_ambiguity_before_coverage() {
        let mut db = FactDb::new();
        let first = db.insert(Fact::EvaluatedImage {
            bank: "ambiguous".into(),
            va_start: 0x8050_0000,
            va_end: 0x8050_0008,
            receipt: evaluated_receipt(),
        });
        let mut other_receipt = evaluated_receipt();
        other_receipt.source_sha256 = "99".repeat(32);
        let second = db.insert(Fact::EvaluatedImage {
            bank: "ambiguous".into(),
            va_start: 0x8060_0000,
            va_end: 0x8060_0008,
            receipt: other_receipt,
        });
        prove_bank(&mut db, "ambiguous", vec![first, second]);

        assert_eq!(
            db.resolve_proven_bank_backing_span("ambiguous", 0x8050_0000, 0x8050_0004),
            BankBackingSpanResolutionV1::Ambiguous
        );
    }

    #[test]
    fn backing_span_rejects_affine_materialized_ambiguity() {
        let mut db = FactDb::new();
        let affine = db.insert(Fact::RomMapping {
            bank: "mixed".into(),
            rom_space: RomAddressSpace::Virtual,
            rom_start: 0x4000,
            rom_end: 0x4008,
            va_start: 0x8070_0000,
            va_end: 0x8070_0008,
        });
        let materialized = db.insert(Fact::EvaluatedImage {
            bank: "mixed".into(),
            va_start: 0x8070_0000,
            va_end: 0x8070_0008,
            receipt: evaluated_receipt(),
        });
        prove_bank(&mut db, "mixed", vec![affine, materialized]);

        assert_eq!(
            db.resolve_proven_bank_backing_span("mixed", 0x8070_0000, 0x8070_0004),
            BankBackingSpanResolutionV1::Ambiguous
        );
    }

    #[test]
    fn backing_span_reports_invalid_request_and_inverted_affine_geometry() {
        let db = FactDb::new();
        assert_eq!(
            db.resolve_proven_bank_backing_span("missing", 4, 4),
            BankBackingSpanResolutionV1::InvalidGeometry
        );
        assert_eq!(
            db.resolve_proven_bank_backing_span("missing", 8, 4),
            BankBackingSpanResolutionV1::InvalidGeometry
        );

        let mut inverted_va = FactDb::new();
        let fact = inverted_va.insert(Fact::RomMapping {
            bank: "inverted-va".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x1008,
            va_start: 0x8080_0008,
            va_end: 0x8080_0000,
        });
        prove_bank(&mut inverted_va, "inverted-va", vec![fact]);
        assert_eq!(
            inverted_va.resolve_proven_bank_backing_span("inverted-va", 0x8080_0000, 0x8080_0004),
            BankBackingSpanResolutionV1::InvalidGeometry
        );

        let mut inverted_rom = FactDb::new();
        let fact = inverted_rom.insert(Fact::RomMapping {
            bank: "inverted-rom".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1010,
            rom_end: 0x1000,
            va_start: 0x8090_0000,
            va_end: 0x8090_0010,
        });
        prove_bank(&mut inverted_rom, "inverted-rom", vec![fact]);
        assert_eq!(
            inverted_rom.resolve_proven_bank_backing_span("inverted-rom", 0x8090_0000, 0x8090_0004),
            BankBackingSpanResolutionV1::InvalidGeometry
        );
    }

    #[test]
    fn backing_span_reports_materialized_output_mismatch() {
        let mut db = FactDb::new();
        let fact = db.insert(Fact::EvaluatedImage {
            bank: "mismatch".into(),
            va_start: 0x80a0_0000,
            va_end: 0x80a0_0010,
            receipt: evaluated_receipt(),
        });
        prove_bank(&mut db, "mismatch", vec![fact]);

        assert_eq!(
            db.resolve_proven_bank_backing_span("mismatch", 0x80a0_0000, 0x80a0_0004),
            BankBackingSpanResolutionV1::InvalidGeometry
        );
    }
