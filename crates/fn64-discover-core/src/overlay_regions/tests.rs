    use super::*;

    fn fallback(source_start: u32, va_start: u32, len: u32) -> DescriptorFallback {
        DescriptorFallback {
            admission_index: 0,
            record_index: 0,
            mapping: MappingHypothesis {
                source_start,
                source_end: source_start + len,
                va_start,
                va_end: va_start + len,
            },
        }
    }

    #[test]
    fn descriptor_corroboration_is_not_gated_on_a_prior_delta_vote_admission() {
        // The deadlock this guards: `admitted` was computed from delta-vote
        // outcomes alone, and only admitted tables were offered descriptor
        // corroboration. A table whose regions all stayed open could never
        // reach the fallback that would resolve them, so it scored zero
        // forever. Here no region votes, yet each decodes as code at its
        // declared VA, so the table must still be admitted.
        let mut rom = vec![0u8; 0x4000];
        // Three disjoint regions of a trivial `jr $ra` + `nop` leaf function.
        for base in [0x1000usize, 0x2000, 0x3000] {
            rom[base..base + 4].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
            rom[base + 4..base + 8].copy_from_slice(&0u32.to_be_bytes());
        }
        let records: Vec<_> = [0x1000u32, 0x2000, 0x3000]
            .iter()
            .enumerate()
            .map(|(index, start)| CandidateRecord {
                rom_start: *start,
                rom_end: start + 8,
                vram_dest: 0x8010_0000 + (index as u32) * 0x1000,
            })
            .collect();
        let table = CandidateTable {
            table_rom_offset: 0x100,
            record_stride: 0x0c,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 8,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records,
        };
        let recovery = admit_overlay_region_tables(
            &rom,
            &SearchConfig {
                min_region_len: 8,
                ..SearchConfig::aki_family()
            },
            &DeltaVoteConfig::default(),
            3,
            vec![table],
        );
        let admission = &recovery.admissions[0];
        assert_eq!(
            admission.mapped_regions, 3,
            "every corroborated region must count toward admission"
        );
        assert!(
            admission.admitted,
            "admission must be re-derived after descriptor fallbacks apply"
        );
    }

    #[test]
    fn two_regions_sharing_a_destination_stay_a_conflict() {
        // Ordinary ambiguity: VA uniqueness must remain the rule. Only heavy
        // concentration reads as a reused slot.
        let shared = vec![
            fallback(0x1000, 0x8020_0000, 0x100),
            fallback(0x2000, 0x8020_0000, 0x100),
        ];
        assert!(!overlapping_destination_is_engine_shape(&shared));
    }

    #[test]
    fn scattered_destinations_are_not_a_swapping_engine() {
        // One source per destination is the resident-overlay shape, whatever
        // the record count.
        let scattered: Vec<_> = (0..32)
            .map(|i| fallback(0x1000 + i * 0x100, 0x8020_0000 + i * 0x1000, 0x80))
            .collect();
        assert!(!overlapping_destination_is_engine_shape(&scattered));
    }

    #[test]
    fn two_abutting_sources_on_one_destination_are_a_swap_pair() {
        // WCW/nWo Revenge: ROM 0x3c770..0x834a0 and 0x834a0..0xdac50 both
        // declare 0x80090000. Two sources is an order of magnitude under the
        // concentration floor, so contiguity carries the evidence instead.
        // One sibling wins a raw delta vote while the other falls back, so
        // the shape is only visible across both evidence sets.
        let fallbacks = vec![fallback(0x834a0, 0x8009_0000, 0x577b0)];
        let mut raw = BTreeSet::new();
        raw.insert(MappingHypothesis {
            source_start: 0x3c770,
            source_end: 0x834a0,
            va_start: 0x8009_0000,
            va_end: 0x8009_0000 + 0x46d30,
        });
        assert!(overlapping_destination_is_engine_shape_across(
            &fallbacks, &raw
        ));
        // The strict (VROM) view sees only the fallback and must not.
        assert!(!overlapping_destination_is_engine_shape(&fallbacks));
    }

    #[test]
    fn non_abutting_sources_on_one_destination_stay_a_conflict() {
        // A gap between the sources means they do not tile a span, so the
        // shared destination is ordinary ambiguity, not a swap pair.
        let fallbacks = vec![fallback(0x90000, 0x8009_0000, 0x1000)];
        let mut raw = BTreeSet::new();
        raw.insert(MappingHypothesis {
            source_start: 0x3c770,
            source_end: 0x834a0,
            va_start: 0x8009_0000,
            va_end: 0x8009_0000 + 0x46d30,
        });
        assert!(!overlapping_destination_is_engine_shape_across(
            &fallbacks, &raw
        ));
    }

    #[test]
    fn many_sources_on_one_destination_read_as_a_reused_slot() {
        // Paper Mario (PAL) measured shape: 319 of 322 records in admitted
        // tables declare 0x80240000. Symmetric VA rejection discards them all,
        // so the swapping engine must be recognized instead.
        let swapped: Vec<_> = (0..24)
            .map(|i| fallback(0x1000 + i * 0x1000, 0x8024_0000, 0x400))
            .collect();
        assert!(overlapping_destination_is_engine_shape(&swapped));
    }

    #[test]
    fn a_swapping_engine_still_yields_to_an_independent_delta_vote() {
        // The safety property: a delta-vote mapping is independently derived,
        // so it outranks a merely declared destination even here.
        let swapped: Vec<_> = (0..24)
            .map(|i| fallback(0x1000 + i * 0x1000, 0x8024_0000, 0x400))
            .collect();
        let mut admissions = vec![(vec![None; 1], 0u32)];
        let mut raw = BTreeSet::new();
        raw.insert(MappingHypothesis {
            source_start: 0xdead_0000,
            source_end: 0xdead_0400,
            va_start: 0x8024_0000,
            va_end: 0x8024_0400,
        });
        let admitted = apply_unique_descriptor_fallbacks(
            &mut admissions,
            &raw,
            swapped,
            |entry| &mut entry.0,
            |entry| &mut entry.1,
        );
        assert!(
            admitted.is_empty(),
            "a conflicting raw delta-vote mapping must still reject declared destinations"
        );
    }

    #[test]
    fn oversized_yaz0_file_cannot_supply_vrom_descriptor_candidates() {
        const HUGE_OUTPUT: u32 = 0xffff_fff0;
        let mut rom = Vec::from(&b"Yaz0"[..]);
        rom.extend_from_slice(&HUGE_OUTPUT.to_be_bytes());
        rom.extend_from_slice(&[0; 8]);
        let file_table = CandidateFileTable {
            table_rom_offset: 0,
            record_stride: 0x10,
            vrom_alignment: 4,
            field_vrom_start: 0,
            field_vrom_end: 4,
            field_rom_start: 8,
            field_rom_end: 12,
            records: vec![crate::file_table::FileTableRecord {
                vrom_start: 0,
                vrom_end: HUGE_OUTPUT,
                rom_start: 0,
                rom_end: rom.len() as u32,
            }],
        };

        let mut limit_hits = BTreeSet::new();
        let candidates = enumerate_vrom_family_tables(
            &rom,
            &file_table,
            &SearchConfig::vrom_family(),
            2,
            VromMaterializationLimits {
                max_decoded_file_bytes: 1024,
            },
            &mut limit_hits,
        );
        assert!(candidates.is_empty());
        assert_eq!(
            limit_hits.into_iter().collect::<Vec<_>>(),
            vec![DecodedFileLimitHit {
                vrom_start: 0,
                vrom_end: HUGE_OUTPUT,
                decoded_file_bytes: HUGE_OUTPUT as usize,
                max_decoded_file_bytes: 1024,
            }]
        );
    }

    /// Straight exhaustive reference retained in tests so the sparse-index
    /// fast path is proved against the original stride/phase/offset walk.
    fn enumerate_family_tables_reference(
        rom_bytes: &[u8],
        config: &SearchConfig,
    ) -> Vec<CandidateTable> {
        let rom_len = rom_bytes.len() as u32;
        if rom_bytes.len() < 12 {
            return Vec::new();
        }
        let mut raw = Vec::new();
        for layout in &DESCRIPTOR_FIELD_LAYOUTS {
            for &stride in &config.strides {
                if stride < layout.span || !stride.is_multiple_of(4) || rom_len < stride {
                    continue;
                }
                let max_base = stride - layout.span;
                let mut base_field = 0u32;
                while base_field <= max_base {
                    let field_rom_start = base_field + layout.rel_rom_start;
                    let field_rom_end = base_field + layout.rel_rom_end;
                    let field_vram_dest = base_field + layout.rel_vram_dest;
                    for &destination_field in layout.destination_fields {
                        let mut offset = config.min_rom_offset;
                        let last_table_start =
                            rom_len.saturating_sub(stride.saturating_mul(config.min_records));
                        while offset <= last_table_start {
                            let first = parse_valid_layout_record(
                                rom_bytes,
                                rom_len,
                                config,
                                offset + base_field,
                                layout,
                                destination_field,
                            );
                            if first.is_none() {
                                offset += 4;
                                continue;
                            }
                            let mut records = Vec::new();
                            let mut base = offset;
                            while base <= rom_len.saturating_sub(stride) {
                                match parse_valid_layout_record(
                                    rom_bytes,
                                    rom_len,
                                    config,
                                    base + base_field,
                                    layout,
                                    destination_field,
                                ) {
                                    Some(record) => {
                                        records.push(record);
                                        base += stride;
                                    }
                                    None => break,
                                }
                            }
                            let exclusive_end_shared_slot_ok =
                                !(layout.rel_vram_end_bound.is_some()
                                    && destination_field == DestinationFieldSemantics::ExclusiveEnd)
                                    || records.windows(2).all(|w| w[0].vram_dest == w[1].vram_dest);
                            if records.len() as u32 >= config.min_records
                                && intervals_non_overlapping(&records)
                                && exclusive_end_shared_slot_ok
                            {
                                raw.push(CandidateTable {
                                    table_rom_offset: offset,
                                    record_stride: stride,
                                    field_rom_start,
                                    field_rom_end,
                                    field_vram_dest,
                                    source_end_field: layout.source_end_field,
                                    destination_field,
                                    records,
                                });
                                offset = base;
                            } else {
                                offset += 4;
                            }
                        }
                    }
                    base_field += 4;
                }
            }
        }
        canonicalize(raw)
    }

    /// Build a big-endian ROM with a planted descriptor table of a chosen
    /// shape. Region bodies are filled with a delta_vote-admissible code
    /// pattern (three distinct `jal`s onto prologues plus enough `lui`) so
    /// the uniqueness filter has something real to admit.
    struct RomBuilder {
        bytes: Vec<u8>,
    }

    impl RomBuilder {
        fn new(len: usize) -> Self {
            Self {
                bytes: vec![0u8; len],
            }
        }
        fn put_u32(&mut self, offset: u32, value: u32) {
            self.bytes[offset as usize..offset as usize + 4].copy_from_slice(&value.to_be_bytes());
        }
        /// Fill `[rom_start, rom_start+len)` with a region mapped to `va_start`
        /// that delta_vote admits: three distinct jals to prologues plus lui.
        fn plant_admissible_region(&mut self, rom_start: u32, len: u32, va_start: u32) {
            self.plant_admissible_bytes(rom_start, len, va_start);
        }
        fn plant_admissible_bytes(&mut self, physical_start: u32, len: u32, va_start: u32) {
            const PROLOGUE: u32 = 0x27bd_ffe0; // addiu $sp,$sp,-0x20
            let lui = 0x3c04_0000 | (va_start >> 16); // lui $a0, hi(va)
            let jal = |target: u32| 0x0c00_0000 | ((target >> 2) & 0x03ff_ffff);
            // Prologues at non-uniform offsets so no second delta aliases.
            let prologues = [0x40u32, 0x90, 0x100];
            self.put_u32(physical_start, jal(va_start + prologues[0]));
            self.put_u32(physical_start + 8, jal(va_start + prologues[1]));
            self.put_u32(physical_start + 16, jal(va_start + prologues[2]));
            for k in 0..4u32 {
                self.put_u32(physical_start + 24 + k * 4, lui);
            }
            for &p in &prologues {
                if p + 4 <= len {
                    self.put_u32(physical_start + p, PROLOGUE);
                }
            }
        }

        fn plant_admissible_and_corroborating_region(
            &mut self,
            physical_start: u32,
            va_start: u32,
        ) {
            let jal = |target: u32| 0x0c00_0000 | ((target >> 2) & 0x03ff_ffff);
            for (offset, word) in [
                (0x00, jal(va_start + 0x40)),
                (0x04, 0),
                (0x08, jal(va_start + 0x90)),
                (0x0c, 0),
                (0x10, jal(va_start + 0x100)),
                (0x14, 0),
                (0x18, 0x3c04_0000 | (va_start >> 16)),
                (0x1c, 0x3c05_0000 | (va_start >> 16)),
                (0x20, 0x3c06_0000 | (va_start >> 16)),
                (0x24, 0x3c07_0000 | (va_start >> 16)),
                (0x28, 0x03e0_0008),
                (0x2c, 0),
            ] {
                self.put_u32(physical_start + offset, word);
            }
            for offset in [0x40, 0x90, 0x100] {
                self.put_u32(physical_start + offset, 0x27bd_ffe0);
                self.put_u32(physical_start + offset + 4, 0x03e0_0008);
                self.put_u32(physical_start + offset + 8, 0);
            }
        }

        /// A small, complete leaf function with no absolute-address evidence:
        /// delta_vote stays open, while descriptor-rooted CFG validation has
        /// an independently decodable return path.
        fn plant_descriptor_corroborating_region(&mut self, physical_start: u32) {
            self.put_u32(physical_start, 0x27bd_ffe0); // addiu $sp,$sp,-0x20
            self.put_u32(physical_start + 4, 0x03e0_0008); // jr $ra
            self.put_u32(physical_start + 8, 0x0000_0000); // delay-slot nop
        }

        fn plant_file_record(
            &mut self,
            offset: u32,
            vrom_start: u32,
            vrom_end: u32,
            rom_start: u32,
        ) {
            self.put_u32(offset, vrom_start);
            self.put_u32(offset + 4, vrom_end);
            self.put_u32(offset + 8, rom_start);
            self.put_u32(offset + 12, 0);
        }
    }

    /// A planted table of a NON-NW4E shape (stride 0x10, fields at +0) is
    /// recovered, and its regions delta_vote-admit.
    #[test]
    fn planted_non_nw4e_table_is_recovered() {
        let mut rom = RomBuilder::new(0x40_000);
        let table_off = 0x2000u32;
        let stride = 0x10u32;
        // Three chained regions.
        let regions = [
            (0x8000u32, 0x8000u32, 0x8010_0000u32),
            (0x10000, 0x6000, 0x8020_0000),
            (0x16000, 0x9000, 0x8030_0000),
        ];
        for (i, &(rom_start, len, va)) in regions.iter().enumerate() {
            let base = table_off + i as u32 * stride;
            rom.put_u32(base, rom_start);
            rom.put_u32(base + 4, rom_start + len);
            rom.put_u32(base + 8, va);
            rom.plant_admissible_region(rom_start, len, va);
        }

        let config = SearchConfig::aki_family();
        assert_eq!(
            enumerate_family_tables(&rom.bytes, &config),
            enumerate_family_tables_reference(&rom.bytes, &config),
        );
        let recovery = recover_overlay_regions(&rom.bytes, &config, &DeltaVoteConfig::default(), 2);

        // The planted table is present as a distinct candidate.
        let found = recovery
            .candidate_tables
            .iter()
            .find(|t| {
                t.interval_set() == vec![(0x8000, 0x10000), (0x10000, 0x16000), (0x16000, 0x1f000)]
            })
            .expect("planted table recovered");
        assert_eq!(found.records.len(), 3);
        assert_eq!(found.record_stride, 0x10);

        // Its regions delta_vote-admit and the table is admitted.
        let admission = recovery
            .admissions
            .iter()
            .find(|a| a.table.interval_set() == found.interval_set())
            .unwrap();
        assert_eq!(admission.mapped_regions, 3);
        assert!(admission.admitted);
        assert_eq!(
            admission.region_deltas[0],
            Some((0x8010_0000u32.wrapping_sub(0x8000), 0x8010_0000))
        );
    }

    #[test]
    fn two_independently_admitted_descriptor_arrays_compose_disjoint_recipes() {
        let mut rom = RomBuilder::new(0x2_0000);
        let mut expected = Vec::new();
        let tables = [
            (0x2000, 0x8000, 0x8010_0000),
            (0x3000, 0x1_0000, 0x8020_0000),
        ]
        .into_iter()
        .map(|(offset, source, dest)| {
            let records = (0..2)
                .map(|index| {
                    let start = source + index * 0x2000;
                    let end = start + 0x1000;
                    let load = dest + index * 0x2000;
                    let data_start = load + 0x800;
                    let data_end = load + 0x1000;
                    let bss_end = load + 0x1200;
                    let fields = [
                        start, end, load, load, data_start, data_start, data_end, data_end, bss_end,
                    ];
                    for (field, word) in fields.into_iter().enumerate() {
                        rom.put_u32(offset + index * 0x24 + field as u32 * 4, word);
                    }
                    rom.plant_admissible_region(start, 0x1000, load);
                    expected.push((start, end, load, bss_end));
                    CandidateRecord {
                        rom_start: start,
                        rom_end: end,
                        vram_dest: load,
                    }
                })
                .collect();
            CandidateTable {
                table_rom_offset: offset,
                record_stride: 0x24,
                field_rom_start: 0,
                field_rom_end: 4,
                field_vram_dest: 8,
                source_end_field: SourceEndSemantics::ExclusiveEnd,
                destination_field: DestinationFieldSemantics::Start,
                records,
            }
        })
        .collect();
        let recovery = admit_overlay_region_tables(
            &rom.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            2,
            tables,
        );
        assert_eq!(recovery.admissions.iter().filter(|a| a.admitted).count(), 2);
        let recipes =
            crate::overlay_recipe::admitted_overlay_load_recipes_v1(&rom.bytes, &recovery).unwrap();
        let actual: Vec<_> = recipes
            .iter()
            .map(|r| (r.rom_start, r.rom_end, r.load_start, r.bss_end))
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn exclusive_end_destination_fields_are_normalized_before_admission() {
        let mut rom = RomBuilder::new(0x40_000);
        let table_off = 0x2000u32;
        let stride = 0x10u32;
        let regions = [
            (0x8000u32, 0x8000u32, 0x8010_0000u32),
            (0x10000, 0x6000, 0x8020_0000),
            (0x16000, 0x9000, 0x8030_0000),
        ];
        for (index, &(rom_start, len, va_start)) in regions.iter().enumerate() {
            let base = table_off + index as u32 * stride;
            rom.put_u32(base, rom_start);
            rom.put_u32(base + 4, rom_start + len);
            rom.put_u32(base + 8, va_start + len);
            rom.plant_admissible_region(rom_start, len, va_start);
        }

        let config = SearchConfig::aki_family();
        let recovery = recover_overlay_regions(&rom.bytes, &config, &DeltaVoteConfig::default(), 2);
        let intervals = vec![(0x8000, 0x10000), (0x10000, 0x16000), (0x16000, 0x1f000)];
        let end = recovery
            .admissions
            .iter()
            .find(|admission| {
                admission.table.interval_set() == intervals
                    && admission.table.destination_field == DestinationFieldSemantics::ExclusiveEnd
            })
            .expect("exclusive-end table variant recovered");

        assert!(end.admitted);
        assert_eq!(
            end.table
                .records
                .iter()
                .map(|record| record.vram_dest)
                .collect::<Vec<_>>(),
            vec![0x8010_0000, 0x8020_0000, 0x8030_0000]
        );
        let start = recovery
            .admissions
            .iter()
            .find(|admission| {
                admission.table.interval_set() == intervals
                    && admission.table.destination_field == DestinationFieldSemantics::Start
            })
            .expect("start-address interpretation remains an explicit candidate");
        assert!(!start.admitted, "delta disagreement cannot admit a layout");
    }

    #[test]
    fn equally_supported_destination_field_semantics_admit_neither() {
        let mut rom = RomBuilder::new(0x30_000);
        let records = [
            (DestinationFieldSemantics::Start, 0x8000, 0x8010_0000),
            (
                DestinationFieldSemantics::ExclusiveEnd,
                0x18000,
                0x8020_0000,
            ),
        ];
        let tables = records
            .into_iter()
            .enumerate()
            .map(|(index, (destination_field, rom_start, va_start))| {
                rom.plant_admissible_region(rom_start, 0x8000, va_start);
                CandidateTable {
                    table_rom_offset: 0x2000 + index as u32 * 0x10,
                    record_stride: 0x10,
                    field_rom_start: 0,
                    field_rom_end: 4,
                    field_vram_dest: 8,
                    source_end_field: SourceEndSemantics::ExclusiveEnd,
                    destination_field,
                    records: vec![CandidateRecord {
                        rom_start,
                        rom_end: rom_start + 0x8000,
                        vram_dest: va_start,
                    }],
                }
            })
            .collect();

        let recovery = admit_overlay_region_tables(
            &rom.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            1,
            tables,
        );

        assert!(recovery
            .admissions
            .iter()
            .all(|admission| !admission.admitted));
    }

    /// A table whose last record is out of bounds is not extended into it:
    /// the run stops at the last valid record, and if fewer than `min_records`
    /// remain the run is not a table at all.
    #[test]
    fn record_out_of_bounds_is_rejected() {
        let mut rom = RomBuilder::new(0x20_000);
        let table_off = 0x2000u32;
        // Two valid records then one whose rom_end exceeds the ROM.
        rom.put_u32(table_off, 0x4000);
        rom.put_u32(table_off + 4, 0x8000);
        rom.put_u32(table_off + 8, 0x8010_0000);
        rom.put_u32(table_off + 0x10, 0x8000);
        rom.put_u32(table_off + 0x14, 0xc000);
        rom.put_u32(table_off + 0x18, 0x8020_0000);
        // Out-of-bounds rom_end.
        rom.put_u32(table_off + 0x20, 0xc000);
        rom.put_u32(table_off + 0x24, 0x00ff_ffff); // > rom_len
        rom.put_u32(table_off + 0x28, 0x8030_0000);

        let config = SearchConfig::aki_family();
        let tables = enumerate_family_tables(&rom.bytes, &config);
        // The two-record prefix is below min_records=3, so no table with the
        // out-of-bounds interval is admitted anywhere.
        assert!(tables.iter().all(|t| t
            .records
            .iter()
            .all(|r| r.rom_end <= rom.bytes.len() as u32)));
        assert!(tables
            .iter()
            .all(|t| !t.interval_set().contains(&(0xc000, 0x00ff_ffff))));
    }

    /// Two distinct candidate tables both survive the raw family search;
    /// delta_vote admissibility keeps only the one whose regions are real
    /// code. The other (coincidental pointer pairs over zero-filled ROM)
    /// stays a candidate but is NOT admitted.
    #[test]
    fn delta_vote_disambiguates_two_candidate_tables() {
        let mut rom = RomBuilder::new(0x60_000);

        // Table A: real code regions -> delta_vote admits.
        let table_a = 0x2000u32;
        let regions_a = [
            (0x8000u32, 0x8000u32, 0x8010_0000u32),
            (0x10000, 0x6000, 0x8020_0000),
            (0x16000, 0x9000, 0x8030_0000),
        ];
        for (i, &(rs, len, va)) in regions_a.iter().enumerate() {
            let base = table_a + i as u32 * 0x10;
            rom.put_u32(base, rs);
            rom.put_u32(base + 4, rs + len);
            rom.put_u32(base + 8, va);
            rom.plant_admissible_region(rs, len, va);
        }

        // Table B: well-formed records pointing at zero-filled ROM regions
        // (no code) -> delta_vote finds no lui segment / no votes, stays open.
        let table_b = 0x3000u32;
        let regions_b = [
            (0x30000u32, 0x4000u32, 0x8040_0000u32),
            (0x34000, 0x4000, 0x8041_0000),
            (0x38000, 0x4000, 0x8042_0000),
        ];
        for (i, &(rs, len, va)) in regions_b.iter().enumerate() {
            let base = table_b + i as u32 * 0x10;
            rom.put_u32(base, rs);
            rom.put_u32(base + 4, rs + len);
            rom.put_u32(base + 8, va);
            // Deliberately leave the region zero-filled: not code.
        }

        let config = SearchConfig::aki_family();
        let recovery = recover_overlay_regions(&rom.bytes, &config, &DeltaVoteConfig::default(), 2);

        let set_a = vec![(0x8000, 0x10000), (0x10000, 0x16000), (0x16000, 0x1f000)];
        let set_b = vec![(0x30000, 0x34000), (0x34000, 0x38000), (0x38000, 0x3c000)];

        // Both are candidates from the raw search.
        assert!(recovery
            .candidate_tables
            .iter()
            .any(|t| t.interval_set() == set_a));
        assert!(recovery
            .candidate_tables
            .iter()
            .any(|t| t.interval_set() == set_b));

        // delta_vote admits only A.
        let a = recovery
            .admissions
            .iter()
            .find(|x| x.table.interval_set() == set_a)
            .unwrap();
        let b = recovery
            .admissions
            .iter()
            .find(|x| x.table.interval_set() == set_b)
            .unwrap();
        assert!(a.admitted, "code-backed table must admit");
        assert!(!b.admitted, "zero-filled table must not admit");
        assert_eq!(b.mapped_regions, 0);

        // The admitted-intervals accessor returns exactly A's intervals.
        assert_eq!(recovery.admitted_intervals(), set_a);
    }

    #[test]
    fn recovery_is_byte_identical_across_runs() {
        let mut rom = RomBuilder::new(0x40_000);
        let table_off = 0x2000u32;
        let regions = [
            (0x8000u32, 0x8000u32, 0x8010_0000u32),
            (0x10000, 0x6000, 0x8020_0000),
            (0x16000, 0x9000, 0x8030_0000),
        ];
        for (i, &(rs, len, va)) in regions.iter().enumerate() {
            let base = table_off + i as u32 * 0x10;
            rom.put_u32(base, rs);
            rom.put_u32(base + 4, rs + len);
            rom.put_u32(base + 8, va);
            rom.plant_admissible_region(rs, len, va);
        }
        let config = SearchConfig::aki_family();
        let first = recover_overlay_regions(&rom.bytes, &config, &DeltaVoteConfig::default(), 2);
        let second = recover_overlay_regions(&rom.bytes, &config, &DeltaVoteConfig::default(), 2);
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap()
        );
    }

    fn descriptor_fallback_fixture(third_va: u32, corroborating_code: bool) -> TableAdmission {
        let mut rom = RomBuilder::new(0x20_000);
        let records = [
            (0x8000u32, 0x400u32, 0x8010_0000u32),
            (0x9000, 0x400, 0x8020_0000),
            (0xa000, 0x400, third_va),
        ];
        for (index, &(rom_start, len, va_start)) in records.iter().enumerate() {
            let descriptor = 0x2000 + index as u32 * 0x10;
            rom.put_u32(descriptor, rom_start);
            rom.put_u32(descriptor + 4, rom_start + len);
            rom.put_u32(descriptor + 8, va_start);
            if index < 2 {
                rom.plant_admissible_region(rom_start, len, va_start);
            } else if corroborating_code {
                rom.plant_descriptor_corroborating_region(rom_start);
            }
        }

        let recovery = recover_overlay_regions(
            &rom.bytes,
            &SearchConfig::vrom_family(),
            &DeltaVoteConfig::default(),
            2,
        );
        recovery
            .admissions
            .into_iter()
            .find(|admission| {
                admission.table.interval_set()
                    == vec![(0x8000, 0x8400), (0x9000, 0x9400), (0xa000, 0xa400)]
            })
            .expect("planted descriptor table recovered")
    }

    #[test]
    fn descriptor_corroborates_delta_open_record() {
        let admission = descriptor_fallback_fixture(0x8030_0000, true);
        assert!(
            admission.admitted,
            "two delta-voted records admit the table"
        );
        assert_eq!(admission.mapped_regions, 3);
        assert_eq!(
            admission.region_deltas[2],
            Some((0x8030_0000u32.wrapping_sub(0xa000), 0x8030_0000))
        );
    }

    #[test]
    fn descriptor_without_region_corroboration_stays_open() {
        let admission = descriptor_fallback_fixture(0x8030_0000, false);
        assert!(admission.admitted);
        assert_eq!(admission.mapped_regions, 2);
        assert_eq!(admission.region_deltas[2], None);
    }

    #[test]
    fn descriptor_overlapping_delta_admitted_va_is_rejected_as_non_unique() {
        let admission = descriptor_fallback_fixture(0x8010_0000, true);
        assert!(admission.admitted);
        assert_eq!(admission.mapped_regions, 2);
        assert_eq!(admission.region_deltas[2], None);
    }

    fn one_delta_mapped_vrom_table(second_va: u32, corroborate_second: bool) -> VromTableAdmission {
        let mut rom = RomBuilder::new(0x20_000);
        for (index, &(vrom_start, vrom_end, physical_start)) in [
            (0x0000, 0x1000, 0x0000),
            (0x1000, 0x2000, 0x4000),
            (0x2000, 0x2400, 0x8000),
            (0x2400, 0x2800, 0x8400),
        ]
        .iter()
        .enumerate()
        {
            rom.plant_file_record(
                0x2000 + index as u32 * 0x10,
                vrom_start,
                vrom_end,
                physical_start,
            );
        }

        let first_va = 0x8010_0000;
        for (index, &(start, end, va)) in [(0x2000, 0x2400, first_va), (0x2400, 0x2800, second_va)]
            .iter()
            .enumerate()
        {
            let descriptor = 0x4000 + index as u32 * 0x10;
            rom.put_u32(descriptor, start);
            rom.put_u32(descriptor + 4, end);
            rom.put_u32(descriptor + 8, va);
        }
        rom.plant_admissible_and_corroborating_region(0x8000, first_va);
        if corroborate_second {
            rom.plant_descriptor_corroborating_region(0x8400);
        }

        recover_vrom_overlay_regions(
            &rom.bytes,
            &SearchConfig::vrom_family(),
            &DeltaVoteConfig::default(),
            &FileTableSearchConfig::n64_family(),
            2,
            2,
        )
        .admissions
        .into_iter()
        .find(|admission| {
            admission.table.interval_set() == vec![(0x2000, 0x2400), (0x2400, 0x2800)]
        })
        .expect("planted VROM descriptor table recovered")
    }

    #[test]
    fn one_delta_mapped_table_with_corroborated_unique_record_is_admitted() {
        let admission = one_delta_mapped_vrom_table(0x8020_0000, true);
        assert!(admission.admitted);
        assert_eq!(admission.mapped_regions, 2);
        assert_eq!(
            admission.region_diagnostics,
            [
                VromRecordMappingDiagnostic::DeltaVoteAndDescriptorCorroborated,
                VromRecordMappingDiagnostic::DescriptorCorroborated,
            ]
        );
    }

    #[test]
    fn one_delta_mapped_table_with_uncorroborated_record_stays_open() {
        let admission = one_delta_mapped_vrom_table(0x8020_0000, false);
        assert!(!admission.admitted);
        assert_eq!(admission.mapped_regions, 1);
        assert!(matches!(
            admission.region_diagnostics[1],
            VromRecordMappingDiagnostic::Open(DescriptorMappingFailure::Rule3Cfg(_))
        ));
    }

    #[test]
    fn one_delta_mapped_table_with_va_conflict_is_rejected() {
        let admission = one_delta_mapped_vrom_table(0x8010_0000, true);
        assert!(!admission.admitted);
        assert_eq!(admission.mapped_regions, 1);
        assert!(admission.region_diagnostics.iter().any(|diagnostic| {
            *diagnostic
                == VromRecordMappingDiagnostic::Open(DescriptorMappingFailure::Rule4VaConflict)
        }));
    }

    #[test]
    fn bounded_short_leaf_is_code_but_same_size_non_code_is_rejected() {
        let mapping = MappingHypothesis {
            source_start: 0x1000,
            source_end: 0x1080,
            va_start: 0x8080_0000,
            va_end: 0x8080_0080,
        };
        let mut leaf = vec![0u8; 0x80];
        leaf[..12].copy_from_slice(&[
            0x27, 0xbd, 0xff, 0xe0, 0x03, 0xe0, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00,
        ]);
        assert_eq!(descriptor_mapping_corroborated(&leaf, mapping), Ok(()));
        assert!(matches!(
            descriptor_mapping_corroborated(&[0u8; 0x80], mapping),
            Err(DescriptorCfgFailure::RanOffEnd { .. })
        ));
    }

    #[test]
    fn descriptor_corroboration_rejects_control_transfer_in_delay_slot() {
        let mapping = MappingHypothesis {
            source_start: 0x1000,
            source_end: 0x1080,
            va_start: 0x8000_0400,
            va_end: 0x8000_0480,
        };
        // `bgez $a0, +4` followed immediately by `jal 0x8000_0440` in its delay
        // slot is architecturally UNPREDICTABLE on VR4300 and traps codegen.
        let mut blob = vec![0u8; 0x80];
        let words: [u32; 5] = [
            0x2402_0001, // addiu $v0, $zero, 1
            0x0481_0001, // bgez $a0, +4 (0x8000_040c)
            0x0c00_0110, // jal 0x8000_0440 (UNPREDICTABLE in delay slot)
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ];
        for (index, word) in words.iter().enumerate() {
            blob[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        assert_eq!(
            descriptor_mapping_corroborated(&blob, mapping),
            Err(DescriptorCfgFailure::ControlTransferInDelaySlot {
                control_pc: 0x8000_0404,
                delay_pc: 0x8000_0408,
                word: 0x0c00_0110,
            })
        );

        // `eret` (`0x4200_0018`) has no delay slot itself, yet executing it
        // inside another transfer's delay slot is also architecturally
        // UNPREDICTABLE and must be rejected identically.
        blob[8..12].copy_from_slice(&0x4200_0018u32.to_be_bytes());
        assert_eq!(
            descriptor_mapping_corroborated(&blob, mapping),
            Err(DescriptorCfgFailure::ControlTransferInDelaySlot {
                control_pc: 0x8000_0404,
                delay_pc: 0x8000_0408,
                word: 0x4200_0018,
            })
        );

        // Replacing the delay slot with a plain instruction makes it valid code.
        blob[8..12].copy_from_slice(&0x0000_0000u32.to_be_bytes());
        assert_eq!(descriptor_mapping_corroborated(&blob, mapping), Ok(()));
    }

    #[test]
    fn descriptor_corroboration_rejects_rejected_transfer_target() {
        let mapping = MappingHypothesis {
            source_start: 0x1000,
            source_end: 0x1080,
            va_start: 0x8000_0400,
            va_end: 0x8000_0480,
        };
        // Direct jump to 0x8000_040c where two back-to-back control transfers
        // sit so `cfg::build_cfg` records a `RejectedTransferTarget`.
        let mut blob = vec![0u8; 0x80];
        let words: [u32; 5] = [
            0x0800_0103, // j 0x8000_040c
            0x0000_0000, // nop
            0x0000_0000, // nop
            0x0800_0104, // j 0x8000_0410
            0x0800_0105, // j 0x8000_0414 (control transfer in delay slot at target)
        ];
        for (index, word) in words.iter().enumerate() {
            blob[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        assert_eq!(
            descriptor_mapping_corroborated(&blob, mapping),
            Err(DescriptorCfgFailure::RejectedTransferTarget {
                source_pc: 0x8000_0400,
                target: 0x8000_040c,
            })
        );
    }

    #[test]
    fn corroborated_one_record_gap_is_admitted_but_isolated_triple_is_not_enumerated() {
        let mut rom = RomBuilder::new(0x20_000);
        let files = [
            (0x0000, 0x1000, 0x0000),
            (0x1000, 0x2000, 0x4000),
            (0x2000, 0x2100, 0x8000),
            (0x2100, 0x2200, 0x8100),
            (0x2200, 0x2300, 0x8200),
            (0x2300, 0x2400, 0x8300),
            (0x2400, 0x2500, 0x8400),
            (0x2500, 0x2600, 0x8500),
        ];
        for (index, &(vrom_start, vrom_end, physical_start)) in files.iter().enumerate() {
            rom.plant_file_record(
                0x2800 + index as u32 * 0x10,
                vrom_start,
                vrom_end,
                physical_start,
            );
        }

        let records = [
            (0x100, 0x2000, 0x2100, 0x8080_0000, 0x8000),
            (0x140, 0x2100, 0x2200, 0x8080_0100, 0x8100),
            (0x200, 0x2200, 0x2300, 0x8080_0200, 0x8200),
            (0x300, 0x2300, 0x2400, 0x8080_0300, 0x8300),
            (0x340, 0x2400, 0x2500, 0x8080_0400, 0x8400),
            // This also corroborates as code, but lies outside the envelope
            // formed by the two ordinary constant-stride table fragments.
            (0x500, 0x2500, 0x2600, 0x8080_0500, 0x8500),
        ];
        for &(table_offset, start, end, va, physical_start) in &records {
            rom.put_u32(0x4000 + table_offset, start);
            rom.put_u32(0x4000 + table_offset + 4, end);
            rom.put_u32(0x4000 + table_offset + 8, va);
            rom.plant_descriptor_corroborating_region(physical_start);
        }

        let recovery = recover_vrom_overlay_regions(
            &rom.bytes,
            &SearchConfig::vrom_family(),
            &DeltaVoteConfig::default(),
            &FileTableSearchConfig::n64_family(),
            2,
            2,
        );
        let gap = recovery
            .admissions
            .iter()
            .find(|admission| admission.table.interval_set() == vec![(0x2200, 0x2300)])
            .expect("one-record gap inside the descriptor envelope");
        assert_eq!(gap.table.record_stride, 0);
        assert!(gap.admitted);
        assert_eq!(gap.mapped_regions, 1);
        assert_eq!(
            gap.region_diagnostics,
            [VromRecordMappingDiagnostic::DescriptorCorroborated]
        );
        assert!(recovery
            .candidate_tables
            .iter()
            .all(|table| table.interval_set() != vec![(0x2500, 0x2600)]));
    }

    #[test]
    fn virtual_table_is_resolved_through_recovered_file_table() {
        let mut rom = RomBuilder {
            bytes: vec![0xff; 0x20_000],
        };
        let file_table_offset = 0x2000u32;
        let files = [
            (0x0000, 0x1000, 0x0000),
            (0x1000, 0x2000, 0x4000),
            (0x2000, 0x6000, 0x8000),
            (0x6000, 0xa000, 0xc000),
            (0xa000, 0xe000, 0x10000),
        ];
        for (index, &(vrom_start, vrom_end, physical_start)) in files.iter().enumerate() {
            rom.plant_file_record(
                file_table_offset + index as u32 * 0x10,
                vrom_start,
                vrom_end,
                physical_start,
            );
        }

        let overlays = [
            (0x2000, 0x6000, 0x8000, 0x8010_0000),
            (0x6000, 0xa000, 0xc000, 0x8020_0000),
            (0xa000, 0xe000, 0x10000, 0x8030_0000),
        ];
        for (index, &(vrom_start, vrom_end, physical_start, va_start)) in
            overlays.iter().enumerate()
        {
            let descriptor = 0x4000 + index as u32 * 0x10;
            rom.put_u32(descriptor, vrom_start);
            rom.put_u32(descriptor + 4, vrom_end);
            rom.put_u32(descriptor + 8, va_start);
            rom.plant_admissible_bytes(physical_start, vrom_end - vrom_start, va_start);
        }

        let recovery = recover_vrom_overlay_regions(
            &rom.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            &FileTableSearchConfig::n64_family(),
            2,
            2,
        );
        let file_table = recovery.file_table.admitted_table.as_ref().unwrap();
        assert_eq!(file_table.table_rom_offset, file_table_offset);
        assert_eq!(
            file_table.translate_uncompressed(RomOffset::new(0x1000)),
            Some(RomOffset::new(0x4000))
        );

        let expected = vec![(0x2000, 0x6000), (0x6000, 0xa000), (0xa000, 0xe000)];
        let admission = recovery
            .admissions
            .iter()
            .find(|admission| admission.table.interval_set() == expected)
            .expect("VROM-located descriptor table recovered");
        assert!(admission.admitted);
        assert_eq!(admission.mapped_regions, 3);
        assert_eq!(recovery.admitted_intervals(), expected);
    }

    #[test]
    fn single_image_file_table_does_not_manufacture_an_overlay_table() {
        let mut rom = RomBuilder {
            bytes: vec![0xff; 0x10_000],
        };
        for (index, &(vrom_start, vrom_end, physical_start)) in [
            (0x0000, 0x1000, 0x0000),
            (0x1000, 0x2000, 0x4000),
            (0x2000, 0x3000, 0x5000),
        ]
        .iter()
        .enumerate()
        {
            rom.plant_file_record(
                0x2000 + index as u32 * 0x10,
                vrom_start,
                vrom_end,
                physical_start,
            );
        }
        let recovery = recover_vrom_overlay_regions(
            &rom.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            &FileTableSearchConfig::n64_family(),
            2,
            2,
        );
        assert!(recovery.file_table.admitted_table.is_some());
        assert!(recovery.candidate_tables.is_empty());
        assert!(recovery.admitted_intervals().is_empty());
    }

    /// One contiguous descriptor array is legible at every multiple of its
    /// true stride, and each alias proposes a strict subset of the dense
    /// table's records. Before this collapsed, Bottom of the 9th admitted the
    /// single array at 0x48038 four times -- at strides 0x10, 0x20, 0x30 and
    /// 0x40 -- and the recipe stage then refused the whole ROM for having no
    /// unique admitted table.
    #[test]
    fn stride_aliases_of_one_array_collapse_to_the_dense_reading() {
        let dense = CandidateTable {
            table_rom_offset: 0x1000,
            record_stride: 0x10,
            field_rom_start: 0x4,
            field_rom_end: 0x8,
            field_vram_dest: 0xc,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: (0..4)
                .map(|i| CandidateRecord {
                    rom_start: 0x2000 + i * 0x100,
                    rom_end: 0x2000 + (i + 1) * 0x100,
                    vram_dest: 0x8010_0000 + i * 0x100,
                })
                .collect(),
        };
        // Every second record of `dense`: a real under-sampling, not a rival.
        let alias = CandidateTable {
            table_rom_offset: 0x1000,
            record_stride: 0x20,
            records: dense.records.iter().step_by(2).cloned().collect(),
            ..dense.clone()
        };
        // Same subset relation, but its stride does not divide -- a distinct
        // array that happens to nest must survive.
        let nested = CandidateTable {
            record_stride: 0x18,
            ..alias.clone()
        };

        let kept = canonicalize(vec![dense.clone(), alias, nested.clone()]);

        assert!(
            kept.iter().any(|t| t.record_stride == dense.record_stride),
            "the dense reading is the real array and must survive"
        );
        assert!(
            !kept.iter().any(|t| t.record_stride == 0x20),
            "a stride multiple proposing a subset is one array under-sampled"
        );
        assert!(
            kept.iter().any(|t| t.record_stride == nested.record_stride),
            "subset alone must not drop a table whose stride is not a multiple"
        );
    }

    /// A record under `min_region_len` is normally dropped -- the floor is a
    /// heuristic about what is worth calling an overlay. But an image that
    /// declares its own length, and agrees with the descriptor about it, has
    /// proven it is a real overlay however small.
    ///
    /// Batman of the Future is why this matters: its rec1 spans 0xd60 bytes,
    /// under the 0x1000 floor, and the destination 0x80281b0c inside that
    /// record's declared allocation was the ROM's last unsupported
    /// destination.
    #[test]
    fn an_image_declaring_its_own_length_survives_the_size_floor() {
        let config = SearchConfig::aki_family();
        let short = config.min_region_len - 0x800;
        let rom_start = 0x4000u32;
        let mut rom = vec![0u8; 0x8000];
        // "MWo2", index, load address, declared length.
        rom[rom_start as usize..rom_start as usize + 4].copy_from_slice(&0x4d57_6f32u32.to_be_bytes());
        rom[rom_start as usize + 12..rom_start as usize + 16]
            .copy_from_slice(&short.to_be_bytes());
        let record = CandidateRecord {
            rom_start,
            rom_end: rom_start + short,
            vram_dest: 0x8010_0000,
        };

        assert!(
            record_valid(&record, rom.len() as u32, &config, &rom),
            "a header-declared length proves the record is real"
        );

        // Same record, no header: the floor applies as before.
        let bare = vec![0u8; 0x8000];
        assert!(
            !record_valid(&record, bare.len() as u32, &config, &bare),
            "without that proof the size floor must still reject it"
        );
    }

    /// The waiver is only ever a licence to admit, never to reject: a header
    /// that disagrees with the descriptor about the length proves nothing.
    #[test]
    fn a_header_length_disagreeing_with_the_record_waives_nothing() {
        let config = SearchConfig::aki_family();
        let short = config.min_region_len - 0x800;
        let rom_start = 0x4000u32;
        let mut rom = vec![0u8; 0x8000];
        rom[rom_start as usize..rom_start as usize + 4].copy_from_slice(&0x4d57_6f32u32.to_be_bytes());
        // Declares a different length than the record spans.
        rom[rom_start as usize + 12..rom_start as usize + 16]
            .copy_from_slice(&(short + 4).to_be_bytes());
        let record = CandidateRecord {
            rom_start,
            rom_end: rom_start + short,
            vram_dest: 0x8010_0000,
        };

        assert!(!record_valid(&record, rom.len() as u32, &config, &rom));
    }

    /// Starting a coarse walk one record early reads neighbouring words as
    /// fields, so a phase-shifted alias mixes genuine borrowed records with
    /// noise and is therefore NOT a subset. Bottom of the 9th's table at
    /// 0x48008 is this shape: two of its four records appear verbatim in the
    /// array at 0x48038, and one is a 4-byte "overlay" over ROM 0x0..0x4.
    #[test]
    fn phase_shifted_alias_mixing_borrowed_and_junk_records_collapses() {
        let dense = CandidateTable {
            table_rom_offset: 0x1000,
            record_stride: 0x10,
            field_rom_start: 0x4,
            field_rom_end: 0x8,
            field_vram_dest: 0xc,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            // Chained: each record's end opens the next record's start.
            records: (0..6)
                .map(|i| CandidateRecord {
                    rom_start: 0x2000 + i * 0x100,
                    rom_end: 0x2000 + (i + 1) * 0x100,
                    vram_dest: 0x8010_0000 + i * 0x100,
                })
                .collect(),
        };
        let alias = CandidateTable {
            record_stride: 0x40,
            records: vec![
                dense.records[1].clone(),
                dense.records[3].clone(),
                CandidateRecord {
                    rom_start: 0x9000,
                    rom_end: 0x9100,
                    vram_dest: 0x8090_0000,
                },
            ],
            ..dense.clone()
        };

        let kept = canonicalize(vec![dense.clone(), alias]);

        assert_eq!(
            kept.len(),
            1,
            "a majority-borrowed reading of a chained array is that array misread"
        );
        assert_eq!(kept[0].record_stride, dense.record_stride);
    }

    /// The gate on the majority-borrowing rule. Two independent arrays may
    /// share records without either being a misreading of the other, so a
    /// coarser table must not suppress a denser one that does not chain.
    #[test]
    fn majority_borrowing_from_an_unchained_table_is_not_an_alias() {
        let scattered = CandidateTable {
            table_rom_offset: 0x1000,
            record_stride: 0x10,
            field_rom_start: 0x4,
            field_rom_end: 0x8,
            field_vram_dest: 0xc,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            // Deliberate gaps: this proposes no contiguous span.
            records: (0..6)
                .map(|i| CandidateRecord {
                    rom_start: 0x2000 + i * 0x400,
                    rom_end: 0x2000 + i * 0x400 + 0x100,
                    vram_dest: 0x8010_0000 + i * 0x100,
                })
                .collect(),
        };
        let sharing = CandidateTable {
            record_stride: 0x20,
            records: vec![scattered.records[0].clone(), scattered.records[2].clone()],
            ..scattered.clone()
        };

        let kept = canonicalize(vec![scattered, sharing]);

        assert_eq!(
            kept.len(),
            2,
            "without the chained shape, shared records are not evidence of misreading"
        );
    }

    #[test]
    fn recovers_vram_first_gapped_and_makerom_segment_layouts() {
        let regions = [
            (0x10000u32, 0x14000u32, 0x8010_0000u32),
            (0x14000u32, 0x18000u32, 0x8014_0000u32),
            (0x18000u32, 0x1c000u32, 0x8018_0000u32),
        ];
        // Layout 2: (vram_dest, rom_start, rom_end), stride 0x10
        // Layout 3: (rom_start, rom_end, _, vram_dest), stride 0x10
        // Layout 4: (vram_start, vram_end_with_bss, rom_start, rom_end), stride 0x10
        for mode in ["vrr", "rr_x_v", "makerom_bss"] {
            let mut rom = RomBuilder::new(0x28_000);
            for (i, &(rs, re, vram)) in regions.iter().enumerate() {
                let len = re - rs;
                rom.plant_admissible_region(rs, len, vram);
                let base = 0x2000 + i as u32 * 0x10;
                match mode {
                    "vrr" => {
                        rom.put_u32(base, vram);
                        rom.put_u32(base + 4, rs);
                        rom.put_u32(base + 8, re);
                    }
                    "rr_x_v" => {
                        rom.put_u32(base, rs);
                        rom.put_u32(base + 4, re);
                        rom.put_u32(base + 8, 0xdead_beef);
                        rom.put_u32(base + 12, vram);
                    }
                    "makerom_bss" => {
                        rom.put_u32(base, vram);
                        rom.put_u32(base + 4, vram + len + 0x400);
                        rom.put_u32(base + 8, rs);
                        rom.put_u32(base + 12, re);
                    }
                    _ => unreachable!(),
                }
            }
            let config = SearchConfig::aki_family();
            let recovery = recover_overlay_regions(&rom.bytes, &config, &DeltaVoteConfig::default(), 2);
            let admitted: Vec<_> = recovery.admissions.iter().filter(|a| a.admitted).collect();
            assert_eq!(admitted.len(), 1, "mode={mode} must uniquely admit");
            assert_eq!(admitted[0].mapped_regions, 3);
            assert_eq!(admitted[0].table.source_end_field, SourceEndSemantics::ExclusiveEnd);
            assert_eq!(admitted[0].table.destination_field, DestinationFieldSemantics::Start);
            assert_eq!(
                enumerate_family_tables(&rom.bytes, &config),
                enumerate_family_tables_reference(&rom.bytes, &config),
                "sparse pre-index must match reference scan for mode={mode}"
            );
            rom.put_u32(0, 0x8037_1240);
            let norm = crate::rom::normalize(&rom.bytes).unwrap();
            let mut db = crate::facts::FactDb::new();
            let banks = crate::banks::scan_recovered_overlay_regions(
                &norm,
                &recovery,
                "recovered_overlays",
                &crate::banks::BankNamePattern::new("overlay_", 0, ""),
                &mut db,
            );
            assert_eq!(banks, ["overlay_0", "overlay_1", "overlay_2"]);
        }

        // Negative control for makerom: vram_end < vram_start + byte_len rejects Layout 4.
        let mut bad = RomBuilder::new(0x28_000);
        for (i, &(rs, re, vram)) in regions.iter().enumerate() {
            bad.plant_admissible_region(rs, re - rs, vram);
            let base = 0x2000 + i as u32 * 0x10;
            bad.put_u32(base, vram);
            bad.put_u32(base + 4, vram + 0x100); // smaller than byte_len 0x4000
            bad.put_u32(base + 8, rs);
            bad.put_u32(base + 12, re);
        }
        let bad_recovery = recover_overlay_regions(
            &bad.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            2,
        );
        // Layout 4 (`field_vram_dest == 0, field_rom_start == 8, field_rom_end == 12`)
        // must never even be enumerated when `vram_end < vram_start + byte_len`.
        assert!(
            !bad_recovery.candidate_tables.iter().any(|t| {
                t.field_vram_dest == 0 && t.field_rom_start == 8 && t.field_rom_end == 12
            }),
            "makerom layout must reject vram_end < vram_start + byte_len"
        );
        // Downstream bank scanning must prove zero overlays from the malformed table.
        bad.put_u32(0, 0x8037_1240);
        let bad_norm = crate::rom::normalize(&bad.bytes).unwrap();
        let mut bad_db = crate::facts::FactDb::new();
        let bad_banks = crate::banks::scan_recovered_overlay_regions(
            &bad_norm,
            &bad_recovery,
            "recovered_overlays",
            &crate::banks::BankNamePattern::new("overlay_", 0, ""),
            &mut bad_db,
        );
        assert!(bad_banks.is_empty());
    }

    #[test]
    fn recovers_byte_length_descriptor_layouts_and_rejects_in_overlay_recipe() {
        let regions = [
            (0x10000u32, 0x4000u32, 0x8010_0000u32),
            (0x14000u32, 0x4000u32, 0x8014_0000u32),
            (0x18000u32, 0x4000u32, 0x8018_0000u32),
        ];
        for vram_first in [false, true] {
            let mut rom = RomBuilder::new(0x28_000);
            for (i, &(rs, len, vram)) in regions.iter().enumerate() {
                rom.plant_admissible_region(rs, len, vram);
                let base = 0x2000 + i as u32 * 0x24;
                if vram_first {
                    rom.put_u32(base, vram);
                    rom.put_u32(base + 4, rs);
                    rom.put_u32(base + 8, len);
                } else {
                    rom.put_u32(base, rs);
                    rom.put_u32(base + 4, len);
                    rom.put_u32(base + 8, vram);
                }
            }
            let config = SearchConfig::aki_family();
            let recovery = recover_overlay_regions(&rom.bytes, &config, &DeltaVoteConfig::default(), 2);
            let admitted: Vec<_> = recovery.admissions.iter().filter(|a| a.admitted).collect();
            assert_eq!(admitted.len(), 1);
            assert_eq!(admitted[0].table.source_end_field, SourceEndSemantics::ByteLength);
            assert_eq!(admitted[0].mapped_regions, 3);
            rom.put_u32(0, 0x8037_1240);
            let norm = crate::rom::normalize(&rom.bytes).unwrap();
            let mut db = crate::facts::FactDb::new();
            let banks = crate::banks::scan_recovered_overlay_regions(
                &norm,
                &recovery,
                "recovered_overlays",
                &crate::banks::BankNamePattern::new("overlay_", 0, ""),
                &mut db,
            );
            assert_eq!(banks, ["overlay_0", "overlay_1", "overlay_2"]);
            let mappings =
                crate::overlay_load_mapping::admitted_overlay_load_mappings_v1(&rom.bytes, &recovery)
                    .unwrap();
            assert_eq!(mappings.len(), 3);
            assert!(
                crate::overlay_recipe::admitted_overlay_load_recipes_v1(&rom.bytes, &recovery)
                    .is_err()
            );
        }
    }

    #[test]
    fn equally_supported_source_end_semantics_admit_neither() {
        let mut rom = RomBuilder::new(0x30_000);
        let specs = [
            (SourceEndSemantics::ExclusiveEnd, 0x8000u32, 0x8010_0000u32),
            (SourceEndSemantics::ByteLength, 0x18000, 0x8020_0000),
        ];
        let tables = specs
            .into_iter()
            .enumerate()
            .map(|(index, (source_end_field, rom_start, va_start))| {
                rom.plant_admissible_region(rom_start, 0x8000, va_start);
                CandidateTable {
                    table_rom_offset: 0x2000 + index as u32 * 0x10,
                    record_stride: 0x10,
                    field_rom_start: 0,
                    field_rom_end: 4,
                    field_vram_dest: 8,
                    source_end_field,
                    destination_field: DestinationFieldSemantics::Start,
                    records: vec![CandidateRecord {
                        rom_start,
                        rom_end: rom_start + 0x8000,
                        vram_dest: va_start,
                    }],
                }
            })
            .collect();
        let recovery = admit_overlay_region_tables(
            &rom.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            1,
            tables,
        );
        assert!(recovery.admissions.iter().all(|a| !a.admitted));
    }

    #[test]
    fn zero_bss_four_word_table_corroborates_canonical_start_semantics() {
        let regions = [
            (0x10000u32, 0x14000u32, 0x8010_0000u32),
            (0x14000u32, 0x18000u32, 0x8014_0000u32),
            (0x18000u32, 0x1c000u32, 0x8018_0000u32),
        ];
        for vram_first in [false, true] {
            let mut rom = RomBuilder::new(0x28_000);
            for (index, &(rom_start, rom_end, vram_start)) in regions.iter().enumerate() {
                let len = rom_end - rom_start;
                rom.plant_admissible_region(rom_start, len, vram_start);
                let vram_end = vram_start + len;
                let base = 0x2000 + index as u32 * 0x10;
                if vram_first {
                    rom.put_u32(base, vram_start);
                    rom.put_u32(base + 4, vram_end);
                    rom.put_u32(base + 8, rom_start);
                    rom.put_u32(base + 12, rom_end);
                } else {
                    rom.put_u32(base, rom_start);
                    rom.put_u32(base + 4, rom_end);
                    rom.put_u32(base + 8, vram_start);
                    rom.put_u32(base + 12, vram_end);
                }
            }
            let recovery = recover_overlay_regions(
                &rom.bytes,
                &SearchConfig::aki_family(),
                &DeltaVoteConfig::default(),
                2,
            );
            let admitted: Vec<_> = recovery.admissions.iter().filter(|a| a.admitted).collect();
            assert_eq!(admitted.len(), 1, "zero-BSS 4-word table (vram_first={vram_first}) must corroborate into one canonical admission");
            assert_eq!(admitted[0].table.source_end_field, SourceEndSemantics::ExclusiveEnd);
            assert_eq!(admitted[0].table.destination_field, DestinationFieldSemantics::Start);
            assert_eq!(admitted[0].mapped_regions, 3);
        }
    }

    #[test]
    fn complete_table_with_conflicting_destinations_cannot_suppress_partial_agreeing_table() {
        let mut rom = RomBuilder::new(0x38_000);
        // Real 3-record table: 2 code regions + 1 data-only region (unmapped by delta_vote).
        rom.plant_admissible_region(0x10000, 0x4000, 0x8010_0000);
        rom.plant_admissible_region(0x14000, 0x4000, 0x8014_0000);
        // 0x18000..0x1c000 stays zeroed (data-only).
        let partial_real = CandidateTable {
            table_rom_offset: 0x2000,
            record_stride: 0x10,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 8,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![
                CandidateRecord {
                    rom_start: 0x10000,
                    rom_end: 0x14000,
                    vram_dest: 0x8010_0000,
                },
                CandidateRecord {
                    rom_start: 0x14000,
                    rom_end: 0x18000,
                    vram_dest: 0x8014_0000,
                },
                CandidateRecord {
                    rom_start: 0x18000,
                    rom_end: 0x1c000,
                    vram_dest: 0x8018_0000,
                },
            ],
        };
        // Misread sibling-column table over the 2 code regions with WRONG destinations.
        let complete_conflicting = CandidateTable {
            table_rom_offset: 0x2000,
            record_stride: 0x10,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 12,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![
                CandidateRecord {
                    rom_start: 0x10000,
                    rom_end: 0x14000,
                    vram_dest: 0x8020_0000, // disagrees with delta_vote (0x8010_0000)
                },
                CandidateRecord {
                    rom_start: 0x14000,
                    rom_end: 0x18000,
                    vram_dest: 0x8024_0000, // disagrees with delta_vote (0x8014_0000)
                },
            ],
        };
        let recovery = admit_overlay_region_tables(
            &rom.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            2,
            vec![partial_real.clone(), complete_conflicting],
        );
        let admitted: Vec<_> = recovery.admissions.iter().filter(|a| a.admitted).collect();
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].table, partial_real);
    }

    #[test]
    fn small_complete_table_cannot_suppress_larger_partial_table_with_more_agreements() {
        let mut rom = RomBuilder::new(0x48_000);
        // Large partial table: 3 agreeing code regions + 1 data-only region (3/4 mapped).
        rom.plant_admissible_region(0x10000, 0x4000, 0x8010_0000);
        rom.plant_admissible_region(0x14000, 0x4000, 0x8014_0000);
        rom.plant_admissible_region(0x18000, 0x4000, 0x8018_0000);
        // Small disjoint 2/2 complete table (2 agreeing code regions).
        rom.plant_admissible_region(0x20000, 0x4000, 0x8020_0000);
        rom.plant_admissible_region(0x24000, 0x4000, 0x8024_0000);
        let large_partial = CandidateTable {
            table_rom_offset: 0x2000,
            record_stride: 0x10,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 8,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![
                CandidateRecord { rom_start: 0x10000, rom_end: 0x14000, vram_dest: 0x8010_0000 },
                CandidateRecord { rom_start: 0x14000, rom_end: 0x18000, vram_dest: 0x8014_0000 },
                CandidateRecord { rom_start: 0x18000, rom_end: 0x1c000, vram_dest: 0x8018_0000 },
                CandidateRecord { rom_start: 0x1c000, rom_end: 0x20000, vram_dest: 0x801c_0000 },
            ],
        };
        let small_complete = CandidateTable {
            table_rom_offset: 0x3000,
            record_stride: 0x10,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 8,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![
                CandidateRecord { rom_start: 0x20000, rom_end: 0x24000, vram_dest: 0x8020_0000 },
                CandidateRecord { rom_start: 0x24000, rom_end: 0x28000, vram_dest: 0x8024_0000 },
            ],
        };
        let recovery = admit_overlay_region_tables(
            &rom.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            2,
            vec![large_partial.clone(), small_complete.clone()],
        );
        let admitted: Vec<_> = recovery
            .admissions
            .iter()
            .filter(|a| a.admitted)
            .map(|a| &a.table)
            .collect();
        assert!(admitted.contains(&&large_partial));
        assert!(admitted.contains(&&small_complete));
    }

    #[test]
    fn rejects_records_whose_loaded_destination_exceeds_vram_hi() {
        // Both byte-length and exclusive-end physical layouts must enforce
        // `vram_dest + byte_len <= config.vram_hi` (0x8080_0000 for aki_family),
        // not merely `vram_dest < config.vram_hi`.
        let mut rom = RomBuilder::new(0x50_000);
        // Valid region within 0x8000_0000..=0x8080_0000.
        rom.plant_admissible_region(0x10_000, 0x4_000, 0x8010_0000);
        // Destination starts inside RDRAM (0x807f_0000) but its 0x20000-byte
        // span ends at 0x8081_0000 > config.vram_hi (0x8080_0000).
        rom.plant_admissible_region(0x20_000, 0x20_000, 0x807f_0000);

        // Layout 5: (rom_start, rom_len, vram_dest)
        rom.put_u32(0x2000, 0x10_000);
        rom.put_u32(0x2004, 0x4_000);
        rom.put_u32(0x2008, 0x8010_0000);
        rom.put_u32(0x200c, 0x20_000);
        rom.put_u32(0x2010, 0x20_000);
        rom.put_u32(0x2014, 0x807f_0000);

        // Layout 1: (rom_start, rom_end, vram_dest)
        rom.put_u32(0x3000, 0x10_000);
        rom.put_u32(0x3004, 0x14_000);
        rom.put_u32(0x3008, 0x8010_0000);
        rom.put_u32(0x300c, 0x20_000);
        rom.put_u32(0x3010, 0x40_000);
        rom.put_u32(0x3014, 0x807f_0000);

        let config = SearchConfig::aki_family();
        let tables = enumerate_family_tables(&rom.bytes, &config);
        assert!(
            tables
                .iter()
                .all(|t| t.destination_field != DestinationFieldSemantics::Start),
            "Start-addressed records overhanging config.vram_hi must not enumerate: {tables:?}"
        );
        assert!(
            tables.iter().flat_map(|t| &t.records).all(|r| r
                .vram_dest
                .checked_add(r.byte_len())
                .is_some_and(|end| end <= config.vram_hi)),
            "every enumerated record's loaded range must fit within config.vram_hi: {tables:?}"
        );
        let recovery = recover_overlay_regions(&rom.bytes, &config, &DeltaVoteConfig::default(), 2);
        assert!(recovery.admissions.iter().all(|a| !a.admitted));

        // Exact boundary (0x807e_0000 + 0x20_000 == 0x8080_0000 == config.vram_hi)
        // remains admissible.
        rom.put_u32(0x2014, 0x807e_0000);
        let tables_at_boundary = enumerate_family_tables(&rom.bytes, &config);
        assert!(
            tables_at_boundary.iter().any(|t| {
                t.table_rom_offset == 0x2000
                    && t.source_end_field == SourceEndSemantics::ByteLength
                    && t.records.len() == 2
                    && t.records[1].vram_dest == 0x807e_0000
            }),
            "exact vram_hi boundary must remain admissible"
        );
    }

    fn sparse_segments() -> RomBuilder {
        let mut rom = RomBuilder::new(0x30000);
        for (i, slot) in [0, 4, 5, 9].into_iter().enumerate() {
            let start = 0x10000 + i as u32 * 0x2000;
            let va = 0x8020_0000 + i as u32 * 0x2100;
            rom.plant_admissible_and_corroborating_region(start, va);
            let fields = [va, va + 0x2100, start, start + 0x2000, va, va + 0x2000, 0];
            for (j, word) in fields.into_iter().enumerate() {
                rom.put_u32(0x2000 + slot * 28 + j as u32 * 4, word);
            }
        }
        rom
    }

    fn recovered_sparse_sources(rom: &RomBuilder, floor: u32) -> Vec<u32> {
        let recovery = recover_overlay_regions(
            &rom.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            floor,
        );
        recovery
            .admitted_intervals()
            .into_iter()
            .map(|(s, _)| s)
            .collect()
    }

    #[test]
    fn sparse_segment_pairs_keep_physical_offsets_and_both_linked_ends() {
        let mut rom = sparse_segments();
        // A short section in a skipped slot is structural evidence only.
        for (i, word) in [
            0x80400000, 0x80400200, 0x22000, 0x22100, 0x80400000, 0x80400080, 0,
        ]
        .into_iter()
        .enumerate()
        {
            rom.put_u32(0x2000 + 28 + i as u32 * 4, word);
        }
        assert_eq!(
            recovered_sparse_sources(&rom, 2),
            [0x10000, 0x12000, 0x14000, 0x16000]
        );
        assert!(recovered_sparse_sources(&rom, 3).is_empty());
        rom.put_u32(0, 0x8037_1240);
        let normalized = crate::rom::normalize(&rom.bytes).unwrap();
        let recovery = recover_overlay_regions(
            &rom.bytes,
            &SearchConfig::aki_family(),
            &DeltaVoteConfig::default(),
            2,
        );
        let mut db = crate::facts::FactDb::new();
        let banks = crate::banks::scan_recovered_overlay_regions(
            &normalized,
            &recovery,
            "segments",
            &crate::banks::BankNamePattern::new("overlay_", 0, ""),
            &mut db,
        );
        assert_eq!(banks.len(), 4);
    }

    #[test]
    fn sparse_segment_pairs_require_geometry_votes_and_clean_cfg() {
        for (offset, value) in [
            (0x2000 + 4, 0x8020_2104),  // allocation gap
            (0x2000 + 16, 0x8020_0004), // text start disagrees
            (0x2000 + 20, 0x8020_2004), // text outside image
            (0x2000 + 28, 1),           // unknown slot
            (0x10000, 0x03e0_0008),     // valid leaf, no third vote
            (0x1002c, 0x03e0_0008),     // control transfer in delay slot
        ] {
            let mut rom = sparse_segments();
            rom.put_u32(offset, value);
            assert_eq!(
                recovered_sparse_sources(&rom, 2),
                [0x12000, 0x14000, 0x16000],
                "offset {offset:#x}"
            );
        }
    }

    #[test]
    fn sparse_segment_pairs_respect_search_limits_and_conflicting_sources() {
        let mut rom = sparse_segments();
        let vote = DeltaVoteConfig::default();
        let mut config = SearchConfig::aki_family();
        config.min_rom_offset = 0x2040;
        let recovery = recover_overlay_regions(&rom.bytes, &config, &vote, 2);
        assert_eq!(
            recovery.admitted_intervals(),
            [(0x12000, 0x14000), (0x14000, 0x16000), (0x16000, 0x18000)]
        );

        // A second dense table independently votes for a shorter span
        // inside the sparse image. The extension must not replace it.
        rom.plant_admissible_and_corroborating_region(0x24000, 0x8030_0000);
        for (i, word) in [0x10000, 0x11f00, 0x8020_0000, 0x24000, 0x26000, 0x8030_0000]
            .into_iter()
            .enumerate()
        {
            rom.put_u32(0x3000 + i as u32 * 4, word);
        }
        let recovery = recover_overlay_regions(&rom.bytes, &SearchConfig::aki_family(), &vote, 2);
        let spans = recovery.admitted_intervals();
        assert!(spans.contains(&(0x10000, 0x11f00)));
        assert!(!spans.contains(&(0x10000, 0x12000)));
    }

    #[test]
    fn sparse_segment_pairs_reject_source_gap_with_valid_text_bounds() {
        let mut rom = sparse_segments();
        rom.put_u32(0x2000 + 12, 0x11ff0);
        rom.put_u32(0x2000 + 20, 0x8020_1ff0);
        assert_eq!(
            recovered_sparse_sources(&rom, 2),
            [0x12000, 0x14000, 0x16000]
        );
    }

    #[test]
    fn sparse_segment_pairs_retract_non_abutting_fallback_and_recheck_floor() {
        let mut rom = sparse_segments();
        rom.plant_descriptor_corroborating_region(0x20000);
        rom.plant_admissible_and_corroborating_region(0x24000, 0x8030_0000);
        for (i, word) in [0x20000, 0x22000, 0x8020_0000, 0x24000, 0x26000, 0x8030_0000]
            .into_iter()
            .enumerate()
        {
            rom.put_u32(0x3000 + i as u32 * 4, word);
        }
        let fallback_table = |rom: &RomBuilder| {
            let recovery = recover_overlay_regions(
                &rom.bytes,
                &SearchConfig::aki_family(),
                &DeltaVoteConfig::default(),
                2,
            );
            recovery
                .admissions
                .into_iter()
                .find(|a| {
                    a.table.records[0].rom_start == 0x20000
                        && a.table.records[0].vram_dest == 0x8020_0000
                })
                .unwrap()
        };
        let after = fallback_table(&rom);
        assert!(recovered_sparse_sources(&rom, 2).contains(&0x10000));
        rom.put_u32(0x2000, 0);
        let before = fallback_table(&rom);
        assert!(before.admitted && before.region_deltas[0].is_some());
        assert_eq!(before.mapped_regions, 2);
        assert_eq!(after.region_deltas, [None, before.region_deltas[1]]);
        assert_eq!(after.mapped_regions, 1);
        assert!(!after.admitted);
    }

    #[test]
    fn shared_slot_fragment_requires_a_corroborated_disjoint_source_gap() {
        let slot = 0x8030_0000;
        let mut rom = vec![0u8; 0x7000];
        let mut fragment = |offset: u32, starts: &[u32]| {
            let mut records = vec![];
            for (i, &start) in starts.iter().enumerate() {
                rom[start as usize..start as usize + 4]
                    .copy_from_slice(&0x03e0_0008u32.to_be_bytes());
                let end = start + 0x1000;
                let fields = [
                    start,
                    end,
                    slot,
                    slot + 8,
                    slot + 8,
                    slot + 0x1000,
                    slot + 0x1000,
                    slot + 0x1020,
                ];
                for (j, word) in fields.iter().enumerate() {
                    let pos = offset as usize + i * 32 + j * 4;
                    rom[pos..pos + 4].copy_from_slice(&word.to_be_bytes());
                }
                records.push(CandidateRecord {
                    rom_start: start,
                    rom_end: end,
                    vram_dest: slot,
                });
            }
            CandidateTable {
                table_rom_offset: offset,
                record_stride: 32,
                field_rom_start: 0,
                field_rom_end: 4,
                field_vram_dest: 8,
                source_end_field: SourceEndSemantics::ExclusiveEnd,
                destination_field: DestinationFieldSemantics::Start,
                records,
            }
        };
        let anchor = fragment(0x100, &[0x1000, 0x3000]);
        fragment(0x140, &[0x4000, 0x2000]);
        let recover = |rom: &[u8]| {
            let mut a = TableAdmission {
                table: anchor.clone(),
                region_deltas: vec![Some((slot - 0x1000, slot)), Some((slot - 0x3000, slot))],
                mapped_regions: 2,
                admitted: true,
            };
            extend_shared_slot(
                rom,
                &SearchConfig::aki_family(),
                &DeltaVoteConfig::default(),
                &mut a,
            );
            a
        };
        let result = recover(&rom);
        assert_eq!(result.region_deltas[3], Some((slot - 0x2000, slot)));
        let recipes =
            crate::overlay_recipe::parse_overlay_load_recipes_v1(&rom, &result.table).unwrap();
        assert_eq!(recipes[3].text_end, slot + 8);
        assert_eq!(recipes[3].bss_end, slot + 0x1020);
        let mut overlap = rom.clone();
        overlap[0x160..0x164].copy_from_slice(&0x1ffcu32.to_be_bytes());
        assert_eq!(recover(&overlap).mapped_regions, 2);
        rom[0x170] ^= 1;
        assert_eq!(recover(&rom).mapped_regions, 2);
    }

    #[test]
    fn nine_word_section_recipe_record_under_size_floor_is_enumerated_and_validated() {
        let config = SearchConfig::aki_family();
        let mut rom = vec![0u8; 0x10_000];
        let write_u32 = |buf: &mut [u8], off: u32, val: u32| {
            buf[off as usize..off as usize + 4].copy_from_slice(&val.to_be_bytes());
        };
        let table_off = 0x2000u32;
        // Record 0: standard >= 0x1000 nine-word section recipe.
        let rec0: [u32; 9] = [
            0x4000,
            0x5000,
            0x8010_0000,
            0x8010_0000,
            0x8010_0800,
            0x8010_0800,
            0x8010_1000,
            0x8010_1000,
            0x8010_1200,
        ];
        // Record 1: small 0x160-byte (< 0x1000) nine-word section recipe with exact
        // section arithmetic (`data_end - load_start == rom_end - rom_start`).
        let rec1: [u32; 9] = [
            0x5000,
            0x5160,
            0x8030_0000,
            0x8030_0000,
            0x8030_00e0,
            0x8030_00e0,
            0x8030_0160,
            0x8030_0160,
            0x8030_0230,
        ];
        for (i, &w) in rec0.iter().enumerate() {
            write_u32(&mut rom, table_off + (i as u32) * 4, w);
        }
        for (i, &w) in rec1.iter().enumerate() {
            write_u32(&mut rom, table_off + 0x24 + (i as u32) * 4, w);
        }

        let tables = enumerate_family_tables(&rom, &config);
        let found = tables
            .iter()
            .find(|t| t.record_stride == 0x24 && t.records.len() == 2)
            .expect("small nine-word section recipe record must survive the 0x1000 floor");
        assert_eq!(found.records[1].rom_start, 0x5000);
        assert_eq!(found.records[1].rom_end, 0x5160);
        assert_eq!(found.records[1].vram_dest, 0x8030_0000);

        // Negative control: corrupting `data_end` breaks the section equation
        // (`data_end - load_start != rom_end - rom_start`), so the 0x1000 floor
        // must reject the small record again.
        let mut bad = rom.clone();
        write_u32(&mut bad, table_off + 0x24 + 6 * 4, 0x8030_0164);
        write_u32(&mut bad, table_off + 0x24 + 7 * 4, 0x8030_0164);
        let bad_tables = enumerate_family_tables(&bad, &config);
        assert!(
            !bad_tables
                .iter()
                .any(|t| t.records.iter().any(|r| r.vram_dest == 0x8030_0000)),
            "mismatched section layout must not waive min_region_len"
        );
    }

    #[test]
    fn layout4_exclusive_end_shared_slot_and_allocation_extent_admits_and_rejects_bad_bounds() {
        const SLOT_VA: u32 = 0x8012_0000;
        let regions = [
            (0x10000u32, 0x4000u32, 0x200u32), // raw delta_vote winner
            (0x18000u32, 0x1800u32, 0x0u32),   // non-abutting CFG-corroborated fallback
            (0x1c000u32, 0x2400u32, 0x400u32), // non-abutting CFG-corroborated fallback
        ];
        let mut rom = RomBuilder::new(0x28_000);
        // Region 0 wins raw delta_vote at SLOT_VA.
        rom.plant_admissible_region(regions[0].0, regions[0].1, SLOT_VA);
        // Regions 1 and 2 decode cleanly as leaf functions at SLOT_VA without internal jals.
        for &(rs, _len, _) in &regions[1..] {
            rom.put_u32(rs, 0x2402_0001); // addiu $v0, $zero, 1
            rom.put_u32(rs + 4, 0x03e0_0008); // jr $ra
            rom.put_u32(rs + 8, 0x0000_0000); // nop
        }
        // Write Layout 4 ExclusiveEnd table `(vram_data_end, vram_bss_end, rom_start, rom_end)`.
        for (i, &(rs, len, bss)) in regions.iter().enumerate() {
            let base = 0x2000 + i as u32 * 0x10;
            let data_end = SLOT_VA + len;
            let bss_end = data_end + bss;
            rom.put_u32(base, data_end);
            rom.put_u32(base + 4, bss_end);
            rom.put_u32(base + 8, rs);
            rom.put_u32(base + 12, rs + len);
        }
        let config = SearchConfig::aki_family();
        let recovery = recover_overlay_regions(&rom.bytes, &config, &DeltaVoteConfig::default(), 2);
        let admitted: Vec<_> = recovery.admissions.iter().filter(|a| a.admitted).collect();
        assert_eq!(admitted.len(), 1, "Layout 4 ExclusiveEnd shared slot must uniquely admit");
        assert_eq!(
            admitted[0].table.destination_field,
            DestinationFieldSemantics::ExclusiveEnd
        );
        assert_eq!(admitted[0].mapped_regions, 3);
        for rec in &admitted[0].table.records {
            assert_eq!(rec.vram_dest, SLOT_VA);
        }
        let mappings =
            crate::overlay_load_mapping::admitted_overlay_load_mappings_v1(&rom.bytes, &recovery)
                .expect("Layout 4 ExclusiveEnd mappings must recover");
        assert_eq!(mappings.len(), 3);
        assert_eq!(mappings[0].allocation_end, Some(SLOT_VA + 0x4200));
        assert_eq!(mappings[1].allocation_end, Some(SLOT_VA + 0x1800));
        assert_eq!(mappings[2].allocation_end, Some(SLOT_VA + 0x2800));

        // Negative 1: vram_bss_end < vram_data_end must not enumerate Layout 4 ExclusiveEnd.
        let mut bad_bss = rom.bytes.clone();
        bad_bss[0x2004..0x2008].copy_from_slice(&(SLOT_VA + 0x3f00).to_be_bytes());
        let bad_tables = enumerate_family_tables(&bad_bss, &config);
        assert!(
            !bad_tables.iter().any(|t| {
                t.destination_field == DestinationFieldSemantics::ExclusiveEnd
                    && t.field_vram_dest == 0
                    && t.field_rom_start == 8
                    && t.field_rom_end == 12
                    && t.records.len() == 3
            }),
            "vram_bss_end < vram_data_end must fail closed for Layout 4 ExclusiveEnd"
        );

        // Negative 2: records resolving to different load starts must not enumerate as Layout 4 ExclusiveEnd.
        let mut bad_slot = rom.bytes.clone();
        bad_slot[0x2010..0x2014].copy_from_slice(&(SLOT_VA + 0x1900).to_be_bytes());
        bad_slot[0x2014..0x2018].copy_from_slice(&(SLOT_VA + 0x1900).to_be_bytes());
        let bad_slot_tables = enumerate_family_tables(&bad_slot, &config);
        assert!(
            !bad_slot_tables.iter().any(|t| {
                t.destination_field == DestinationFieldSemantics::ExclusiveEnd
                    && t.field_vram_dest == 0
                    && t.field_rom_start == 8
                    && t.field_rom_end == 12
                    && t.records.len() == 3
            }),
            "divergent Layout 4 ExclusiveEnd load starts must fail closed"
        );
    }

    #[test]
    fn contiguous_chain_bridges_single_subfloor_record_and_rejects_gapped_subfloor() {
        let config = SearchConfig::aki_family();
        let make_rom = |gap: u32| {
            let mut rom = vec![0u8; 0x30_000];
            let write_u32 = |buf: &mut [u8], off: u32, val: u32| {
                buf[off as usize..off as usize + 4].copy_from_slice(&val.to_be_bytes());
            };
            let records = [
                (0x10000u32, 0x12000u32, 0x8020_0000u32),
                // Sub-floor record (`0x400 < 0x1000`, `>= 0x80`).
                (0x12000u32 + gap, 0x12400u32 + gap, 0x8020_0000u32),
                (0x12400u32 + gap, 0x14400u32 + gap, 0x8020_0000u32),
                (0x14400u32 + gap, 0x16400u32 + gap, 0x8020_0000u32),
            ];
            for (i, &(rs, re, va)) in records.iter().enumerate() {
                let base = 0x2000 + i as u32 * 0x10;
                write_u32(&mut rom, base, rs);
                write_u32(&mut rom, base + 4, re);
                write_u32(&mut rom, base + 8, va);
            }
            rom
        };

        // Positive: exact contiguous chain bridges across the 0x400-byte record.
        let chained = make_rom(0);
        let tables = enumerate_family_tables(&chained, &config);
        let bridged = tables
            .iter()
            .find(|t| t.record_stride == 0x10 && t.records.len() == 4)
            .expect("contiguous chain must bridge single sub-floor record");
        assert_eq!(bridged.records.len(), 4);
        assert_eq!(bridged.records[1].byte_len(), 0x400);

        // Negative: a 0x10-byte ROM gap breaks chaining and must refuse bridging.
        let gapped = make_rom(0x10);
        let gapped_tables = enumerate_family_tables(&gapped, &config);
        assert!(
            !gapped_tables
                .iter()
                .any(|t| t.records.iter().any(|r| r.byte_len() == 0x400)),
            "non-chaining gap must not bridge a sub-floor record"
        );
    }

    #[test]
    fn proven_shared_slot_admits_same_va_fallback_and_rejects_partial_overlap() {
        const SLOT_VA: u32 = 0x8020_0000;
        let mut rom = RomBuilder::new(0x30_000);
        // Two raw delta_vote winners at SLOT_VA (non-abutting).
        rom.plant_admissible_region(0x10000, 0x4000, SLOT_VA);
        rom.plant_admissible_region(0x16000, 0x4000, SLOT_VA);
        // Third record: leaf function at SLOT_VA (no internal jals -> fallback).
        rom.put_u32(0x1c000, 0x2402_0007);
        rom.put_u32(0x1c004, 0x03e0_0008);
        rom.put_u32(0x1c008, 0x0000_0000);
        let build_with_third_va = |third_va: u32| {
            let mut copy = rom.bytes.clone();
            let recs = [
                (0x10000u32, 0x14000u32, SLOT_VA),
                (0x16000u32, 0x1a000u32, SLOT_VA),
                (0x1c000u32, 0x1d000u32, third_va),
            ];
            for (i, &(rs, re, va)) in recs.iter().enumerate() {
                let base = 0x2000 + i * 0x10;
                copy[base..base + 4].copy_from_slice(&rs.to_be_bytes());
                copy[base + 4..base + 8].copy_from_slice(&re.to_be_bytes());
                copy[base + 8..base + 12].copy_from_slice(&va.to_be_bytes());
            }
            recover_overlay_regions(
                &copy,
                &SearchConfig::aki_family(),
                &DeltaVoteConfig::default(),
                2,
            )
        };

        // Positive: fallback at exact SLOT_VA is admitted alongside the two raw winners.
        let ok_rec = build_with_third_va(SLOT_VA);
        let ok_adm: Vec<_> = ok_rec.admissions.iter().filter(|a| a.admitted).collect();
        assert_eq!(ok_adm.len(), 1);
        assert_eq!(ok_adm[0].mapped_regions, 3);
        assert_eq!(ok_adm[0].region_deltas[2].map(|(_, va)| va), Some(SLOT_VA));

        // Negative: partial overlap at SLOT_VA + 0x100 MUST fail closed.
        let bad_rec = build_with_third_va(SLOT_VA + 0x100);
        let bad_adm: Vec<_> = bad_rec.admissions.iter().filter(|a| a.admitted).collect();
        assert_eq!(bad_adm.len(), 1);
        assert_eq!(
            bad_adm[0].region_deltas[2], None,
            "partial VA overlap at a different start address must remain rejected"
        );
    }
