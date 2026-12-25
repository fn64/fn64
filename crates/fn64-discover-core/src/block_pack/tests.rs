    use super::*;
    use crate::cfg::BlockTerminator;
    use crate::facts::{
        evaluated_image_receipt_sha256_v1, EvaluatedImageReceiptV1, Fact,
        MaterializationEvaluatorV1, MaterializedImageSourceV1, ProofState, RomAddressSpace,
    };
    use crate::materialized_image::evaluate_materialized_image_v1;
    use flate2::{write::DeflateEncoder, Compression};
    use fn64_cpu_runtime::{BankId, CpuFaultKind, ExecutionKey, GuestPc, InstructionBudget};
    use std::collections::BTreeSet;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    const BANK_A: u64 = 0x11;
    const BANK_B: u64 = 0x22;
    const ENTRY_PC: u32 = 0x8000_1000;
    const HOLE_PC: u32 = 0x8000_1010;
    const UNIQUE_B_PC: u32 = 0x8000_2000;
    const ROM_BASE: u32 = 0x1000;
    const JR_RA: u32 = 0x03e0_0008;
    const NOP: u32 = 0x0000_0000;

    fn rom_with(words: &[u32]) -> NormalizedRom {
        let bank = words
            .iter()
            .flat_map(|word| word.to_be_bytes())
            .collect::<Vec<_>>();
        let mut bytes = vec![0u8; ROM_BASE as usize + bank.len()];
        bytes[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&ENTRY_PC.to_be_bytes());
        bytes[ROM_BASE as usize..].copy_from_slice(&bank);
        crate::normalize(&bytes).unwrap()
    }

    fn raw_deflate_stream(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut stream = Vec::with_capacity(6 + compressed.len());
        stream.extend_from_slice(&[0x11, 0x72]);
        stream.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        stream.extend_from_slice(&compressed);
        stream
    }

    fn materialized_fixture() -> (NormalizedRom, FactDb, EvaluatedImageReceiptV1, Vec<u8>) {
        let output = [NOP, JR_RA, NOP]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect::<Vec<_>>();
        let encoded = raw_deflate_stream(&output);
        let mut rom_bytes = vec![0; (ROM_BASE as usize + encoded.len() + 3) & !3];
        rom_bytes[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        rom_bytes[8..12].copy_from_slice(&ENTRY_PC.to_be_bytes());
        rom_bytes[ROM_BASE as usize..ROM_BASE as usize + encoded.len()].copy_from_slice(&encoded);
        let rom = crate::normalize(&rom_bytes).unwrap();
        let source = MaterializedImageSourceV1 {
            rom_space: RomAddressSpace::Physical,
            rom_start: ROM_BASE,
            rom_end: ROM_BASE + encoded.len() as u32,
            cursor: 0,
        };
        let mut facts = FactDb::new();
        let evaluation = evaluate_materialized_image_v1(
            &rom,
            &facts,
            &source,
            &MaterializationEvaluatorV1::HeaderedRawDeflateSequenceV1 { stream_count: 1 },
            MaterializedImageLimitsV1::default(),
        )
        .unwrap();
        let receipt = evaluation.receipt().clone();
        let image = facts.insert(Fact::EvaluatedImage {
            bank: "boot".into(),
            va_start: ENTRY_PC,
            va_end: ENTRY_PC + output.len() as u32,
            receipt: receipt.clone(),
        });
        facts
            .conclude(
                "bank:boot",
                ProofState::Proven,
                vec![image],
                "test evaluated image",
            )
            .unwrap();
        (rom, facts, receipt, output)
    }

    fn reachable_block(
        start_va: u32,
        end_va: u32,
        terminator: BlockTerminator,
    ) -> ReachableCodeBlock {
        ReachableCodeBlock {
            bank: "boot".into(),
            start_va,
            end_va,
            authoritative_roots: crate::block_proof::AuthoritativeReachabilityRoots::new([
                ENTRY_PC,
            ])
            .unwrap(),
            backing: BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: ROM_BASE + (start_va - ENTRY_PC),
                rom_end: ROM_BASE + (end_va - ENTRY_PC),
            },
            terminator,
        }
    }

    #[test]
    fn observed_execution_augments_exact_words_and_required_delay_slot() {
        let jal = 0x0c00_0800;
        let rom = rom_with(&[NOP, jal, NOP, NOP]);
        let digest = crate::trace::NormalizedRomDigest::try_from(rom.sha256.clone()).unwrap();
        let report = crate::trace::IngestReport {
            header: crate::trace::TraceHeader {
                schema_version: crate::trace::TRACE_SCHEMA_VERSION,
                normalized_rom_sha256: digest,
                trace_id: "observed-aot-test".into(),
                producer: "synthetic-test".into(),
            },
            completion: crate::trace::TraceCompletion::Completed,
            final_sequence: 2,
            counts: crate::trace::TraceEventCounts {
                executed_pc: 1,
                ..Default::default()
            },
            observations_with_unknown_bank: 0,
            facts: vec![crate::trace::ObservedTraceFact::ExecutedPc {
                sequence: 1,
                pc: crate::trace::ObservedAddress {
                    address: ENTRY_PC + 4,
                    bank: crate::trace::BankContext::Known {
                        bank: "boot".into(),
                        activation: 0,
                    },
                },
            }],
            exhaustiveness: Vec::new(),
        };
        let mut bank = MaterializedPackedBank {
            bank: "boot".into(),
            bank_id: BANK_A,
            blocks: vec![MaterializedPackedBlock {
                start_va: ENTRY_PC,
                words: vec![NOP],
            }],
        };

        let augmented = augment_with_observed_execution(
            &mut bank, &report, &rom, "boot", 0, ROM_BASE, ENTRY_PC, 16,
        )
        .unwrap();
        assert_eq!(
            augmented,
            ObservedExecutionAugmentReport {
                observed_words: 1,
                required_delay_slot_words: 1,
                newly_admitted_words: 2,
            }
        );
        assert_eq!(bank.blocks.len(), 1);
        assert_eq!(bank.blocks[0].start_va, ENTRY_PC);
        assert_eq!(bank.blocks[0].words, vec![NOP, jal, NOP]);
    }

    #[test]
    fn severed_proven_delay_slot_is_reattached_to_its_control_block() {
        let rom = rom_with(&[NOP, JR_RA, NOP]);
        let control = reachable_block(
            ENTRY_PC,
            ENTRY_PC + 8,
            BlockTerminator::Fallthrough { next: ENTRY_PC + 8 },
        );
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
            (ENTRY_PC + 8, WordClass::ProvenCode),
        ]);
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&control)],
            &word_class,
            &rom,
            &crate::facts::FactDb::new(),
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 0x0c);
        assert_eq!(
            geometry[0].backing,
            BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: ROM_BASE,
                rom_end: ROM_BASE + 0x0c,
            }
        );
    }

    #[test]
    fn admitted_delay_slot_is_not_duplicated() {
        let rom = rom_with(&[NOP, JR_RA, NOP, JR_RA, NOP]);
        let control = reachable_block(
            ENTRY_PC,
            ENTRY_PC + 8,
            BlockTerminator::Fallthrough { next: ENTRY_PC + 8 },
        );
        let next = reachable_block(ENTRY_PC + 8, ENTRY_PC + 0x14, BlockTerminator::Return);
        let word_class = (0..5)
            .map(|index| (ENTRY_PC + index * 4, WordClass::ProvenCode))
            .collect();
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&control), PackBlockView::from(&next)],
            &word_class,
            &rom,
            &crate::facts::FactDb::new(),
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 8);
        assert_eq!(geometry[1].start_va, ENTRY_PC + 8);
    }

    #[test]
    fn control_shaped_word_with_unproven_successor_is_not_extended() {
        let rom = rom_with(&[NOP, JR_RA, JR_RA]);
        let control = reachable_block(ENTRY_PC, ENTRY_PC + 0x0c, BlockTerminator::Return);
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
            (ENTRY_PC + 8, WordClass::ProvenCode),
        ]);
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&control)],
            &word_class,
            &rom,
            &crate::facts::FactDb::new(),
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 0x0c);
    }

    #[test]
    fn materialized_pack_rederives_receipt_and_extends_tagged_delay_slot() {
        let (rom, facts, receipt, output) = materialized_fixture();
        let receipt_sha256 = evaluated_image_receipt_sha256_v1(&receipt);
        let block = ReachableCodeBlock {
            bank: "boot".into(),
            start_va: ENTRY_PC,
            end_va: ENTRY_PC + 8,
            authoritative_roots: crate::block_proof::AuthoritativeReachabilityRoots::new([
                ENTRY_PC,
            ])
            .unwrap(),
            backing: BankBackingSpanV1::Materialized {
                receipt_sha256: receipt_sha256.clone(),
                output_start: 0,
                output_end: 8,
            },
            terminator: BlockTerminator::Fallthrough { next: ENTRY_PC + 8 },
        };
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
            (ENTRY_PC + 8, WordClass::ProvenCode),
        ]);
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&block)],
            &word_class,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 12);
        assert_eq!(
            geometry[0].backing,
            BankBackingSpanV1::Materialized {
                receipt_sha256: receipt_sha256.clone(),
                output_start: 0,
                output_end: 12,
            }
        );

        let pack = BlockPackV1 {
            schema_version: BLOCK_PACK_SCHEMA_V3,
            normalized_rom_sha256: rom.sha256.clone(),
            banks: vec![PackedBankV1 {
                bank: "boot".into(),
                bank_id: BANK_A,
                blocks: vec![PackedBlockV1 {
                    start_va: ENTRY_PC,
                    end_va: ENTRY_PC + 12,
                    backing: geometry[0].backing.clone(),
                    bytes_sha256: sha256_hex(&output),
                    terminator: block.terminator.clone(),
                }],
            }],
        };
        let materialized = materialize_block_pack_with_facts(&pack, &rom, Some(&facts)).unwrap();
        assert_eq!(materialized[0].blocks[0].words, vec![NOP, JR_RA, NOP]);
        let wire = serde_json::to_string(&pack).unwrap();
        assert!(wire.contains("\"kind\":\"materialized\""));
        assert!(!wire.contains("\"words\""));

        let mut tampered_receipt = receipt;
        tampered_receipt.streams[0].output_sha256 = "00".repeat(32);
        let tampered_digest = evaluated_image_receipt_sha256_v1(&tampered_receipt);
        let mut tampered_facts = FactDb::new();
        let tampered_image = tampered_facts.insert(Fact::EvaluatedImage {
            bank: "boot".into(),
            va_start: ENTRY_PC,
            va_end: ENTRY_PC + 12,
            receipt: tampered_receipt,
        });
        tampered_facts
            .conclude(
                "bank:boot",
                ProofState::Proven,
                vec![tampered_image],
                "test tampered evaluated image",
            )
            .unwrap();
        let mut tampered_pack = pack;
        let BankBackingSpanV1::Materialized { receipt_sha256, .. } =
            &mut tampered_pack.banks[0].blocks[0].backing
        else {
            panic!("test pack is materialized")
        };
        *receipt_sha256 = tampered_digest;
        assert!(matches!(
            materialize_block_pack_with_facts(&tampered_pack, &rom, Some(&tampered_facts),),
            Err(BlockPackError::EvaluatedImageRederivation {
                error: MaterializedImageErrorV1::ReceiptMismatch { .. },
                ..
            })
        ));
    }

    #[test]
    fn legacy_v1_v2_block_wires_deserialize_to_affine_backing() {
        let terminator = serde_json::to_value(BlockTerminator::Return).unwrap();
        let v1 = serde_json::json!({
            "start_va": ENTRY_PC,
            "end_va": ENTRY_PC + 4,
            "rom_start": ROM_BASE,
            "rom_end": ROM_BASE + 4,
            "bytes_sha256": "11".repeat(32),
            "terminator": terminator,
        });
        let v1: PackedBlockV1 = serde_json::from_value(v1).unwrap();
        assert_eq!(
            v1.backing,
            BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: ROM_BASE,
                rom_end: ROM_BASE + 4,
            }
        );
        validate_schema_backing(BLOCK_PACK_SCHEMA_V1, "boot", &v1).unwrap();
        validate_packed_geometry("boot", std::slice::from_ref(&v1)).unwrap();

        let v2 = serde_json::json!({
            "start_va": ENTRY_PC,
            "end_va": ENTRY_PC + 4,
            "rom_space": "Virtual",
            "rom_start": 0x2000,
            "rom_end": 0x2004,
            "bytes_sha256": "22".repeat(32),
            "terminator": BlockTerminator::Return,
        });
        let v2: PackedBlockV1 = serde_json::from_value(v2).unwrap();
        assert_eq!(
            v2.backing,
            BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Virtual,
                rom_start: 0x2000,
                rom_end: 0x2004,
            }
        );
        validate_schema_backing(BLOCK_PACK_SCHEMA_V2, "boot", &v2).unwrap();
        validate_packed_geometry("boot", std::slice::from_ref(&v2)).unwrap();
    }

    fn synthetic_pack() -> (BlockPackV1, NormalizedRom) {
        let words = [0x2402_0007u32, 0, 0x2402_0009, 0x2403_0005];
        let mut bytes = vec![0u8; ROM_BASE as usize + words.len() * 4];
        bytes[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&ENTRY_PC.to_be_bytes());
        for (index, word) in words.into_iter().enumerate() {
            let start = ROM_BASE as usize + index * 4;
            bytes[start..start + 4].copy_from_slice(&word.to_be_bytes());
        }
        let rom = crate::normalize(&bytes).unwrap();
        let block = |start_va: u32, word_index: u32| {
            let rom_start = ROM_BASE + word_index * 4;
            PackedBlockV1 {
                start_va,
                end_va: start_va + 4,
                backing: BankBackingSpanV1::RomAffine {
                    rom_space: crate::facts::RomAddressSpace::Physical,
                    rom_start,
                    rom_end: rom_start + 4,
                },
                bytes_sha256: sha256_hex(&rom.bytes[rom_start as usize..rom_start as usize + 4]),
                terminator: crate::cfg::BlockTerminator::Fallthrough { next: start_va + 4 },
            }
        };
        (
            BlockPackV1 {
                schema_version: BLOCK_PACK_SCHEMA_V1,
                normalized_rom_sha256: rom.sha256.clone(),
                banks: vec![
                    PackedBankV1 {
                        bank: "resident".into(),
                        bank_id: BANK_A,
                        blocks: vec![block(ENTRY_PC, 0), block(0x8000_1020, 1)],
                    },
                    PackedBankV1 {
                        bank: "overlay".into(),
                        bank_id: BANK_B,
                        blocks: vec![block(ENTRY_PC, 2), block(UNIQUE_B_PC, 3)],
                    },
                ],
            },
            rom,
        )
    }

    fn source_config() -> BlockProgramSourceConfig {
        BlockProgramSourceConfig {
            entry: ExecutionKey::new(BankId::new(BANK_A), GuestPc::new(ENTRY_PC)),
            instruction_budget: InstructionBudget::new(2).unwrap(),
            link_calls: fn64_cpu_runtime_codegen::LinkCallLowering::Pinned(&[]),
        }
    }

    #[test]
    fn block_program_source_is_deterministic_sparse_and_identity_bound() {
        let (pack, rom) = synthetic_pack();
        let source = emit_block_program_source(&pack, &rom, source_config()).unwrap();
        let mut reordered = pack.clone();
        reordered.banks.reverse();
        for bank in &mut reordered.banks {
            bank.blocks.reverse();
        }
        assert_eq!(
            source,
            emit_block_program_source(&reordered, &rom, source_config()).unwrap()
        );
        assert_eq!(
            source
                .matches("GeneratedBankRunner::new_with_artifact_identity")
                .count(),
            2
        );
        assert!(!source.contains("GeneratedBankRunner::new("));
        assert!(source.contains("0x80001000..=0x80001003 | 0x80001020..=0x80001023"));
        assert!(!source.contains("0x80001004..=0x8000101F"));
        assert!(source.contains("pub fn entry_lookup(target_pc: GuestPc)"));
        assert!(source.contains("CpuFaultKind::AmbiguousPc"));
    }

    #[test]
    fn block_program_source_rejects_unadmitted_entry_and_malformed_pack() {
        let (pack, rom) = synthetic_pack();
        let config = BlockProgramSourceConfig {
            entry: ExecutionKey::new(BankId::new(BANK_A), GuestPc::new(HOLE_PC)),
            instruction_budget: InstructionBudget::new(2).unwrap(),
            link_calls: fn64_cpu_runtime_codegen::LinkCallLowering::Pinned(&[]),
        };
        assert!(matches!(
            emit_block_program_source(&pack, &rom, config),
            Err(BlockProgramSourceError::EntryFault(fn64_cpu_runtime::CpuFault {
                at,
                kind: CpuFaultKind::UnmappedPc {
                    bank_start: ENTRY_PC,
                    bank_end: 0x8000_1024,
                },
            })) if at == config.entry
        ));

        let mut wrong_schema = pack.clone();
        // A version newer than any this build supports, so the check stays
        // meaningful as supported versions are added.
        wrong_schema.schema_version = BLOCK_PACK_SCHEMA_V3 + 1;
        assert!(matches!(
            materialize_block_pack(&wrong_schema, &rom),
            Err(BlockPackError::UnsupportedSchema { .. })
        ));

        let mut false_legacy_virtual = pack.clone();
        let BankBackingSpanV1::RomAffine { rom_space, .. } =
            &mut false_legacy_virtual.banks[0].blocks[0].backing
        else {
            panic!("synthetic V1 block is affine")
        };
        *rom_space = RomAddressSpace::Virtual;
        assert!(matches!(
            materialize_block_pack_with_facts(
                &false_legacy_virtual,
                &rom,
                Some(&crate::facts::FactDb::new()),
            ),
            Err(BlockPackError::LegacySchemaVirtualBacking {
                bank,
                start_va: ENTRY_PC,
            }) if bank == "resident"
        ));

        let mut malformed = pack;
        malformed.banks[0].blocks[0].end_va += 4;
        assert!(matches!(
            materialize_block_pack(&malformed, &rom),
            Err(BlockPackError::InvalidGeometry { .. })
        ));

        let (mut trailing_bytes, rom) = synthetic_pack();
        let BankBackingSpanV1::RomAffine { rom_end, .. } =
            &mut trailing_bytes.banks[0].blocks[0].backing
        else {
            panic!("synthetic V1 block is affine")
        };
        *rom_end += 1;
        assert!(matches!(
            materialize_block_pack(&trailing_bytes, &rom),
            Err(BlockPackError::InvalidGeometry { .. })
        ));
    }

    #[test]
    fn generated_block_program_compiles_executes_and_rejects_ambiguity() {
        let (pack, rom) = synthetic_pack();
        let source = emit_block_program_source(&pack, &rom, source_config()).unwrap();
        let wrapper = format!(
            r#"{source}

fn main() {{
    let artifact = ProgramArtifactIdentity::new([0xA5; 32]);
    let program = build_block_program(artifact).unwrap();
    assert_eq!(entry(), ExecutionKey::new(BankId::new({BANK_A}), GuestPc::new({ENTRY_PC})));
    assert_eq!(instruction_budget().get(), 2);

    let evidence = program.evidence_snapshot();
    assert_eq!(evidence.banks.len(), 2);
    assert!(evidence.banks.iter().all(|bank| bank.runner_artifact_identity == artifact));
    assert_eq!(evidence.banks[0].spans.len(), 2);
    assert_eq!(evidence.banks[0].spans[0].vram_start, GuestPc::new({ENTRY_PC}));
    assert_eq!(evidence.banks[0].spans[1].vram_start, GuestPc::new(0x8000_1020));

    assert!(matches!(
        entry_lookup(GuestPc::new({ENTRY_PC})),
        Err(CpuFault {{
            kind: CpuFaultKind::AmbiguousPc {{
                first_candidate,
                second_candidate,
                candidate_count: 2,
            }},
            ..
        }}) if first_candidate == BankId::new({BANK_A}) && second_candidate == BankId::new({BANK_B})
    ));
    assert_eq!(
        transfer_lookup(BankId::new({BANK_A}), GuestPc::new({ENTRY_PC})).unwrap(),
        ExecutionKey::new(BankId::new({BANK_A}), GuestPc::new({ENTRY_PC}))
    );
    assert_eq!(
        transfer_lookup(BankId::new({BANK_B}), GuestPc::new({ENTRY_PC})).unwrap(),
        ExecutionKey::new(BankId::new({BANK_B}), GuestPc::new({ENTRY_PC}))
    );
    assert_eq!(
        transfer_lookup(BankId::new({BANK_A}), GuestPc::new({UNIQUE_B_PC})).unwrap(),
        ExecutionKey::new(BankId::new({BANK_B}), GuestPc::new({UNIQUE_B_PC}))
    );
    assert!(matches!(
        entry_lookup(GuestPc::new({HOLE_PC})),
        Err(CpuFault {{
            at,
            kind: CpuFaultKind::UnmappedPc {{
                bank_start: {ENTRY_PC},
                bank_end: 0x8000_1024,
            }},
        }}) if at == ExecutionKey::new(BankId::new({BANK_A}), GuestPc::new({HOLE_PC}))
    ));
    assert!(matches!(
        transfer_lookup(BankId::new({BANK_A}), GuestPc::new({HOLE_PC})),
        Err(CpuFault {{
            at,
            kind: CpuFaultKind::UnmappedPc {{
                bank_start: {ENTRY_PC},
                bank_end: 0x8000_1024,
            }},
        }}) if at == ExecutionKey::new(BankId::new({BANK_A}), GuestPc::new({HOLE_PC}))
    ));

    let mut backing = vec![0u8; fn64_cpu_runtime::RDRAM_LEN];
    let mut mem = Rdram::new(&mut backing);
    let mut ctx = RecompContext::default();

    // Memory holds something else than the bank was generated from.
    let run = program.run(entry(), instruction_budget(), &mut ctx, &mut mem);
    assert_eq!((run.instructions, ctx.r_u32(2)), (0, 0));
    assert!(matches!(run.exit, BlockExit::ImageChanged {{ at, .. }} if at == entry()));

    mem.store_w(0xffff_ffff_0000_0000 | u64::from({ENTRY_PC}u32), 0x2402_0007);
    let run = program.run(entry(), instruction_budget(), &mut ctx, &mut mem);
    assert_eq!(ctx.r_u32(2), 7);
    assert_eq!(run.instructions, 1);
    assert_eq!(
        run.exit,
        BlockExit::ResolveTransfer {{
            source_bank: BankId::new({BANK_A}),
            target_pc: GuestPc::new(0x8000_1004),
        }}
    );
}}
"#
        );
        compile_and_run(&wrapper);
    }

    /// Its runners have one clock's timing baked in, so an engine on the other
    /// clock must refuse the file.
    #[test]
    fn block_program_source_compiles_only_against_its_own_clock() {
        use fn64_runtime::TimingRevision::{self, Block, Issue};
        const PLAY: TimingRevision = TimingRevision::PLAY;
        let (pack, rom) = synthetic_pack();
        let source = emit_block_program_source(&pack, &rom, source_config()).unwrap();
        let stamp = |clock| {
            format!(
                "pub const FN64_BLOCK_PROGRAM_CLOCK: ::fn64_runtime::TimingRevision = \
                 ::fn64_runtime::TimingRevision::{clock:?};\n"
            )
        };
        assert!(source.contains(&stamp(PLAY)), "{source}");

        let other = if PLAY == Block { Issue } else { Block };
        let foreign = source.replace(
            &format!("TimingRevision::{PLAY:?}"),
            &format!("TimingRevision::{other:?}"),
        );
        assert!(foreign.contains(&stamp(other)));
        let (compile, _) = compile(&format!("{foreign}\nfn main() {{}}\n"));
        assert!(!compile.status.success());
        let errors = String::from_utf8_lossy(&compile.stderr);
        assert!(
            errors.contains("block program was generated for another clock"),
            "{errors}"
        );
    }

    fn compile_and_run(source: &str) {
        let (compile, temp) = compile(source);
        assert!(
            compile.status.success(),
            "generated source failed to compile:\nstdout:\n{}\nstderr:\n{}\nsource:\n{}",
            String::from_utf8_lossy(&compile.stdout),
            String::from_utf8_lossy(&compile.stderr),
            source
        );
        let run = Command::new(temp.0.join("generated-block-program"))
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "generated source failed to execute:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn compile(source: &str) -> (std::process::Output, TempDir) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let (rlibs, dependency_dirs) = generated_source_link_inputs();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!(
            "fn64-block-program-source-{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&temp).unwrap();
        let temp = TempDir(temp);
        let source_path = temp.0.join("main.rs");
        let binary_path = temp.0.join("generated-block-program");
        std::fs::write(&source_path, source).unwrap();
        let mut rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
        rustc
            .arg("--edition=2021")
            .arg(&source_path)
            .arg("-o")
            .arg(&binary_path);
        for (name, rlib) in &rlibs {
            rustc.arg("--extern").arg(format!("{name}={}", rlib.display()));
        }
        for dir in &dependency_dirs {
            rustc.arg("-L").arg(format!("dependency={}", dir.display()));
        }
        (rustc.output().unwrap(), temp)
    }

    fn generated_source_link_inputs() -> (BTreeMap<String, PathBuf>, BTreeSet<PathBuf>) {
        // Cargo reports fresh artifacts too. Its messages bind the runtimes and
        // transitive dependencies to one build, even when each unit has its own directory.
        let cargo = Command::new(env!("CARGO"))
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .args([
                "build",
                "-p",
                env!("CARGO_PKG_NAME"),
                "--lib",
                "--frozen",
                "--message-format=json",
            ])
            .output()
            .expect("run Cargo to locate the engine crates and their dependencies");
        let stdout = String::from_utf8(cargo.stdout).expect("UTF-8 Cargo JSON messages");
        assert!(
            cargo.status.success(),
            "Cargo could not locate the engine artifacts:\n{}\n{stdout}",
            String::from_utf8_lossy(&cargo.stderr),
        );

        let mut dependency_dirs = BTreeSet::new();
        let mut rlibs = BTreeMap::new();
        for line in stdout.lines() {
            let message: serde_json::Value = serde_json::from_str(line).expect("Cargo JSON message");
            if message["reason"] != "compiler-artifact" {
                continue;
            }
            for filename in message["filenames"].as_array().expect("Cargo artifact paths") {
                let filename = PathBuf::from(filename.as_str().expect("Cargo artifact path"));
                dependency_dirs.insert(filename.parent().expect("artifact directory").to_owned());
                let name = message["target"]["name"].as_str().expect("Cargo target name");
                if ["fn64_cpu_runtime", "fn64_runtime"].contains(&name)
                    && filename.extension().is_some_and(|ext| ext == "rlib")
                {
                    assert!(filename.is_file(), "Cargo reported a missing artifact: {filename:?}");
                    let earlier = rlibs.insert(name.to_owned(), filename);
                    assert_eq!(earlier, None, "two {name} rlibs in one build");
                }
            }
        }
        assert_eq!(rlibs.len(), 2, "engine rlibs in {dependency_dirs:?}: {rlibs:?}");
        (rlibs, dependency_dirs)
    }

    #[test]
    fn installed_control_in_delay_slot_detector_flags_back_to_back_controls_only() {
        let bnel: u32 = 0x5555_5555;
        let beql: u32 = 0x5334_5533;
        let eret: u32 = 0x4200_0018;
        let rom = rom_with(&[NOP, bnel, beql, JR_RA, NOP, JR_RA, eret]);
        let facts = FactDb::new();
        let mut cache = MaterializedBackingSpanCacheV1::default();

        // Data-decoded block ending in `bnel` + `beql` in its delay slot.
        let bad_block = InstalledCodeBlock {
            bank: "overlay".into(),
            start_va: ENTRY_PC,
            end_va: ENTRY_PC + 12,
            backing: BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: ROM_BASE,
                rom_end: ROM_BASE + 12,
            },
            terminator: BlockTerminator::BranchLikely {
                target: ENTRY_PC,
                fallthrough: ENTRY_PC + 12,
                link: false,
            },
        };
        assert!(installed_block_has_control_in_delay_slot(
            &bad_block,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut cache,
        )
        .unwrap());

        // `jr $ra; eret` also places a prohibited control transfer in the delay slot.
        let eret_block = InstalledCodeBlock {
            bank: "overlay".into(),
            start_va: ENTRY_PC + 20,
            end_va: ENTRY_PC + 28,
            backing: BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: ROM_BASE + 20,
                rom_end: ROM_BASE + 28,
            },
            terminator: BlockTerminator::Return,
        };
        assert!(installed_block_has_control_in_delay_slot(
            &eret_block,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut cache,
        )
        .unwrap());

        // Ordinary valid block (`jr $ra; nop`) must remain admitted.
        let good_block = InstalledCodeBlock {
            bank: "overlay".into(),
            start_va: ENTRY_PC + 12,
            end_va: ENTRY_PC + 20,
            backing: BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: ROM_BASE + 12,
                rom_end: ROM_BASE + 20,
            },
            terminator: BlockTerminator::Return,
        };
        assert!(!installed_block_has_control_in_delay_slot(
            &good_block,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut cache,
        )
        .unwrap());

        // A 1-word severed control block (`byte_len < 8`) is NOT dropped here
        // so `complete_severed_delay_slots` / adjacent lookahead still applies.
        let severed = InstalledCodeBlock {
            bank: "overlay".into(),
            start_va: ENTRY_PC + 12,
            end_va: ENTRY_PC + 16,
            backing: BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: ROM_BASE + 12,
                rom_end: ROM_BASE + 16,
            },
            terminator: BlockTerminator::Return,
        };
        assert!(!installed_block_has_control_in_delay_slot(
            &severed,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut cache,
        )
        .unwrap());
    }

    fn proven_physical_boot_facts(byte_len: u32) -> FactDb {
        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: "boot".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: ROM_BASE,
            rom_end: ROM_BASE + byte_len,
            va_start: ENTRY_PC,
            va_end: ENTRY_PC + byte_len,
        });
        facts
            .conclude(
                "bank:boot",
                ProofState::Proven,
                vec![mapping],
                "test physical bank",
            )
            .unwrap();
        facts
    }

    fn extract_match_arm(src: &str, pc: u32) -> &str {
        let exact = format!("        {pc:#010X} => {{\n");
        let (arm_tail, merged) = if let Some(start) = src.find(&exact) {
            (&src[start + exact.len()..], false)
        } else {
            let range_end = format!("..={pc:#010X} => {{\n");
            let arm_start = src
                .find(&range_end)
                .unwrap_or_else(|| panic!("missing match arm for {pc:#010X}:\n{src}"));
            (&src[arm_start + range_end.len()..], true)
        };
        let end = arm_tail
            .find("\n        }\n")
            .unwrap_or_else(|| panic!("unterminated match arm for {pc:#010X}:\n{src}"));
        let arm = &arm_tail[..end];
        if !merged {
            return arm;
        }
        let comment = format!("            // {pc:#010X}: ");
        let word_start = arm
            .find(&comment)
            .unwrap_or_else(|| panic!("missing word section for {pc:#010X}:\n{arm}"));
        &arm[word_start..]
    }

    #[test]
    fn severed_unclassified_backed_delay_slot_is_folded_and_emits_reserved_exception() {
        // Reproduces the exact `MissingArchitecturalDelayWord` failure mode:
        // a control transfer whose delay slot decodes as `Instruction::Unknown`
        // (left unclassified as `None` or `WordClass::Unknown`) was truncated
        // at the invalid leader into a `Fallthrough` block. Both multi-word
        // and 1-word severed blocks must fold the backed delay word so dense
        // sharding emits the architectural `ReservedInstruction` exception
        // inside the branch arm (with taken-only execution for branch-likely)
        // instead of failing with `MissingArchitecturalDelayWord`.
        let beqzl: u32 = 0x5100_0002;
        let invalid_word: u32 = 0xec00_003f;
        assert!(matches!(
            fn64_cpu_runtime::decode(beqzl),
            fn64_cpu_runtime::Instruction::Beql {
                rs: 8,
                rt: 0,
                off: 2,
            }
        ));
        assert!(matches!(
            fn64_cpu_runtime::decode(invalid_word),
            fn64_cpu_runtime::Instruction::Unknown { .. }
        ));
        let rom = rom_with(&[NOP, beqzl, invalid_word, beqzl, invalid_word]);
        let facts = proven_physical_boot_facts(20);

        let multi_word = reachable_block(
            ENTRY_PC,
            ENTRY_PC + 8,
            BlockTerminator::Fallthrough { next: ENTRY_PC + 8 },
        );
        let single_word = reachable_block(
            ENTRY_PC + 12,
            ENTRY_PC + 16,
            BlockTerminator::Fallthrough {
                next: ENTRY_PC + 16,
            },
        );
        // Exercise both `None` (ENTRY_PC + 8) and `Some(WordClass::Unknown)`
        // (ENTRY_PC + 16) unclassified delay slots.
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
            (ENTRY_PC + 12, WordClass::ProvenCode),
            (ENTRY_PC + 16, WordClass::Unknown),
        ]);
        let mut cache = MaterializedBackingSpanCacheV1::default();
        let geometry = complete_severed_delay_slots(
            &[
                PackBlockView::from(&multi_word),
                PackBlockView::from(&single_word),
            ],
            &word_class,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut cache,
        )
        .unwrap();

        assert_eq!(geometry[0].start_va, ENTRY_PC);
        assert_eq!(geometry[0].end_va, ENTRY_PC + 12);
        assert_eq!(
            geometry[0].backing,
            BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: ROM_BASE,
                rom_end: ROM_BASE + 12,
            }
        );
        assert_eq!(geometry[1].start_va, ENTRY_PC + 12);
        assert_eq!(geometry[1].end_va, ENTRY_PC + 20);
        assert_eq!(
            geometry[1].backing,
            BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: ROM_BASE + 12,
                rom_end: ROM_BASE + 20,
            }
        );

        // Verify the dense shard emitter accepts the completed words and,
        // inside the branch arm specifically, emits the hardware-accurate
        // ReservedInstruction exception ONLY on the taken path of `beqzl`
        // with exact delay-slot PC, branch EPC, and `branch_delay: true`,
        // while the not-taken path annuls the delay slot and falls through.
        for (idx, geom) in geometry.iter().enumerate() {
            let bytes = materialize_pack_backing_span(
                &rom,
                Some(&facts),
                "boot",
                geom.start_va,
                geom.end_va,
                &geom.backing,
                MaterializedImageLimitsV1::default(),
                &mut cache,
            )
            .unwrap();
            let words: Vec<u32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_be_bytes)
                .collect();
            let src = fn64_cpu_runtime_codegen::emit_dense_bank_shard_runner_function(
                &fn64_cpu_runtime_codegen::DenseBankShardInput {
                    name: &format!("shard_{idx}"),
                    bank: BankId::new(BANK_A),
                    image_vram_start: ENTRY_PC,
                    image_vram_end: ENTRY_PC + 20,
                    artifact_vram_start: ENTRY_PC,
                    artifact_vram_end: ENTRY_PC + 20,
                    shard_vram_start: geom.start_va,
                    words: &words,
                    delay_lookahead: None,
                    verify_live_words: false,
                },
                fn64_cpu_runtime_codegen::LinkCallLowering::Pinned(&[]),
            )
            .expect("completed severed block must emit without MissingArchitecturalDelayWord");

            let branch_pc = geom.end_va - 8;
            let delay_pc = geom.end_va - 4;
            let fallthrough_pc = geom.end_va;
            let branch_arm = extract_match_arm(&src, branch_pc);
            let taken_marker = "            if ctx.r(8) == 0i64 as u64 {\n";
            let (before_taken, after_if) = branch_arm
                .split_once(taken_marker)
                .unwrap_or_else(|| panic!("missing branch-likely taken guard:\n{branch_arm}"));
            let (taken_body, not_taken_tail) = after_if
                .split_once("\n            }\n")
                .unwrap_or_else(|| panic!("unterminated branch-likely taken block:\n{branch_arm}"));

            assert!(
                src.contains(&format!("let expected_bank = BankId::new({BANK_A:#018X});")),
                "shard must bind expected_bank to {BANK_A:#018X}:\n{src}"
            );
            assert!(
                !before_taken.contains("ReservedInstruction")
                    && !before_taken.contains("BlockExit::Fault"),
                "delay-slot fault must not execute before branch-likely condition:\n{branch_arm}"
            );
            assert!(
                taken_body.contains(&format!(
                    "at: ExecutionKey::new(expected_bank, GuestPc::new({delay_pc:#010X})),"
                )),
                "branch arm taken path must fault at delay-slot PC {delay_pc:#010X}:\n{taken_body}"
            );
            assert!(
                taken_body.contains("exception: CpuException::ReservedInstruction,"),
                "branch arm taken path must emit ReservedInstruction:\n{taken_body}"
            );
            assert!(
                taken_body.contains(&format!("epc: GuestPc::new({branch_pc:#010X}),")),
                "branch arm taken path must report branch PC {branch_pc:#010X} as EPC:\n{taken_body}"
            );
            assert!(
                taken_body.contains("branch_delay: true,")
                    && !taken_body.contains("branch_delay: false,"),
                "branch arm taken path must set branch_delay: true:\n{taken_body}"
            );
            assert!(
                !not_taken_tail.contains("ReservedInstruction")
                    && !not_taken_tail.contains("BlockExit::Fault"),
                "not-taken path of branch-likely must annul the invalid delay slot:\n{not_taken_tail}"
            );
            assert!(
                not_taken_tail.contains(&format!("GuestPc::new({fallthrough_pc:#010X})")),
                "not-taken path of branch-likely must fall through to {fallthrough_pc:#010X}:\n{not_taken_tail}"
            );
        }
    }

    #[test]
    fn severed_proven_data_delay_slot_is_not_folded() {
        let beqzl: u32 = 0x5100_0002;
        let invalid_word: u32 = 0xec00_003f;
        let rom = rom_with(&[NOP, beqzl, invalid_word]);
        let facts = proven_physical_boot_facts(12);
        let block = reachable_block(
            ENTRY_PC,
            ENTRY_PC + 8,
            BlockTerminator::Fallthrough { next: ENTRY_PC + 8 },
        );
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
            (ENTRY_PC + 8, WordClass::ProvenData),
        ]);
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&block)],
            &word_class,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 8);
        assert_eq!(geometry[0].backing, block.backing);
    }

    #[test]
    fn severed_conflict_delay_slot_is_not_folded() {
        let beqzl: u32 = 0x5100_0002;
        let invalid_word: u32 = 0xec00_003f;
        let rom = rom_with(&[NOP, beqzl, invalid_word]);
        let facts = proven_physical_boot_facts(12);
        let block = reachable_block(
            ENTRY_PC,
            ENTRY_PC + 8,
            BlockTerminator::Fallthrough { next: ENTRY_PC + 8 },
        );
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
            (ENTRY_PC + 8, WordClass::Conflict),
        ]);
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&block)],
            &word_class,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 8);
        assert_eq!(geometry[0].backing, block.backing);
    }

    #[test]
    fn severed_unclassified_backed_delay_slot_is_folded_for_materialized_image() {
        let (rom, facts, receipt, _output) = materialized_fixture();
        let receipt_sha256 = evaluated_image_receipt_sha256_v1(&receipt);
        let block = ReachableCodeBlock {
            bank: "boot".into(),
            start_va: ENTRY_PC,
            end_va: ENTRY_PC + 8,
            authoritative_roots: crate::block_proof::AuthoritativeReachabilityRoots::new([
                ENTRY_PC,
            ])
            .unwrap(),
            backing: BankBackingSpanV1::Materialized {
                receipt_sha256: receipt_sha256.clone(),
                output_start: 0,
                output_end: 8,
            },
            terminator: BlockTerminator::Fallthrough { next: ENTRY_PC + 8 },
        };
        // Delay slot at ENTRY_PC + 8 is intentionally absent from `word_class`.
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
        ]);
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&block)],
            &word_class,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 12);
        assert_eq!(
            geometry[0].backing,
            BankBackingSpanV1::Materialized {
                receipt_sha256,
                output_start: 0,
                output_end: 12,
            }
        );
    }

    #[test]
    fn severed_delay_slot_past_bank_backing_end_is_not_extended() {
        // ROM has 12 bytes, but the proven bank image ends at 8 bytes.
        let rom = rom_with(&[NOP, JR_RA, NOP]);
        let facts = proven_physical_boot_facts(8);
        let block = reachable_block(
            ENTRY_PC,
            ENTRY_PC + 8,
            BlockTerminator::Fallthrough { next: ENTRY_PC + 8 },
        );
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
        ]);
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&block)],
            &word_class,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 8);
    }

    #[test]
    fn control_in_predecessor_delay_slot_is_not_extended_even_when_backed() {
        // `[NOP, JR_RA, JR_RA]` already has the second `JR_RA` sitting in the
        // first `JR_RA`'s delay slot. Even when a fourth word exists in the
        // proven bank backing span, `complete_severed_delay_slots` must NOT
        // absorb that unrelated word.
        let rom = rom_with(&[NOP, JR_RA, JR_RA, NOP]);
        let facts = proven_physical_boot_facts(16);
        let control = reachable_block(ENTRY_PC, ENTRY_PC + 12, BlockTerminator::Return);
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
            (ENTRY_PC + 8, WordClass::ProvenCode),
        ]);
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&control)],
            &word_class,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 12);
    }

    #[test]
    fn admitted_unclassified_delay_slot_is_not_duplicated() {
        let rom = rom_with(&[NOP, JR_RA, NOP, JR_RA, NOP]);
        let facts = proven_physical_boot_facts(20);
        let control = reachable_block(
            ENTRY_PC,
            ENTRY_PC + 8,
            BlockTerminator::Fallthrough { next: ENTRY_PC + 8 },
        );
        let next = reachable_block(ENTRY_PC + 8, ENTRY_PC + 20, BlockTerminator::Return);
        let word_class = BTreeMap::from([
            (ENTRY_PC, WordClass::ProvenCode),
            (ENTRY_PC + 4, WordClass::ProvenCode),
        ]);
        let geometry = complete_severed_delay_slots(
            &[PackBlockView::from(&control), PackBlockView::from(&next)],
            &word_class,
            &rom,
            &facts,
            MaterializedImageLimitsV1::default(),
            &mut MaterializedBackingSpanCacheV1::default(),
        )
        .unwrap();
        assert_eq!(geometry[0].end_va, ENTRY_PC + 8);
        assert_eq!(geometry[1].start_va, ENTRY_PC + 8);
    }
