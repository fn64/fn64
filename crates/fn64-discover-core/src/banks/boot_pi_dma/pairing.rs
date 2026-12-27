//! Structural leads only. No activation authority or bank facts are produced.

use super::*;
use fn64_cpu_runtime::decoder::Instruction;
use serde::Serialize;

const MAX_SITES: usize = 1024;
const MAX_GROUPS: usize = 256;

/// Private, content-free diagnostic. A structural pair still lacks every
/// execution proof named in `unverified`.
#[derive(Debug, Serialize)]
pub struct BootPiDmaPairs {
    schema: &'static str,
    rom_prefix: String,
    unverified: [&'static str; 4],
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Unavailable { reason: ScanUnavailable },
    LimitExceeded { sites: usize, groups: usize },
    Scanned {
        wrappers: usize,
        candidates: usize,
        unresolved_calls: usize,
        pairs: usize,
        groups: Vec<Group>,
    },
}

#[derive(Debug, Serialize)]
struct Group {
    physical_start: u32,
    sites: Vec<Site>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct Site {
    call_pc: u32,
    wrapper_va: Option<u32>,
    va_start: u32,
    va_end: u32,
    physical_end: u32,
    rom_span: Option<(u32, u32)>,
    continuation_pc: u32,
    target: Option<u32>,
    missing: BTreeSet<Missing>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Missing {
    IneligibleWrite,
    VerifiedWrapper,
    DistinctSibling,
    PhysicalAlias,
    PartialOverlap,
    IneligibleOverlap,
    BootCodeWrite,
    UniqueContinuation,
    WrapperDelay,
    ImmediateDirectCall,
    TransferDelay,
    TargetInWrite,
}

/// Inspect boot alone, independently of the winning discovery strategy.
pub fn diagnose_boot_pi_dma_pairs(rom: &NormalizedRom, db: &FactDb) -> BootPiDmaPairs {
    BootPiDmaPairs {
        schema: "fn64.boot-pi-dma-pairs.v1",
        rom_prefix: rom.sha256.chars().take(12).collect(),
        unverified: [
            "successful_submission",
            "matching_completion",
            "no_conflicting_writes_through_fetch",
            "active_catalog_generation",
        ],
        outcome: match collect_boot_loads(rom, db) {
            Ok(scan) => analyze(&scan, MAX_SITES, MAX_GROUPS),
            Err(reason) => Outcome::Unavailable { reason },
        },
    }
}

fn analyze(scan: &BootScan, site_limit: usize, group_limit: usize) -> Outcome {
    let sites = scan.ineligible.len()
        + scan
            .all_candidates
            .iter()
            .map(|load| load.sources.len())
            .sum::<usize>();
    let groups = scan
        .all_candidates
        .iter()
        .map(|load| load.phys_start)
        .chain(scan.ineligible.iter().map(|write| write.phys_start))
        .collect::<BTreeSet<_>>()
        .len();
    // Never truncate the set of competitors before checking conflicts.
    if sites > site_limit || groups > group_limit {
        return Outcome::LimitExceeded { sites, groups };
    }

    let index = DominatingChainIndex::build(&scan.cfg, &scan.boot_roots);
    // Any proven boot instruction may support a wrapper or its call chain.
    // Include writes through the other KSEG alias and partial-word clobbers.
    let boot = direct_mapped_physical_span(scan.boot_va_start, scan.boot_va_end)
        .expect("collected boot span");
    let code_write = scan.ineligible.iter().any(|write| {
        let start = write.phys_start.max(boot.start);
        let end = write.phys_end.min(boot.end);
        if start >= end {
            return false;
        }
        let lo = scan.boot_va_start + ((start - boot.start) & !3);
        let hi = scan.boot_va_start + (end - boot.start);
        scan.cfg.word_class.range(lo..hi).any(|(_, class)| *class == WordClass::ProvenCode)
    });
    let mut by_start = BTreeMap::<u32, Vec<Site>>::new();
    for load in &scan.all_candidates {
        let mut conflicts = BTreeSet::new();
        if code_write {
            conflicts.insert(Missing::BootCodeWrite);
        }
        let mut sibling = false;
        for other in &scan.all_candidates {
            if other.key == load.key
                || !spans_overlap(load.phys_start, load.phys_end, other.phys_start, other.phys_end)
            {
                continue;
            }
            if other.phys_start != load.phys_start {
                conflicts.insert(Missing::PartialOverlap);
            } else if other.key.va_start != load.key.va_start {
                conflicts.insert(Missing::PhysicalAlias);
            } else {
                sibling = true;
            }
        }
        if !sibling {
            conflicts.insert(Missing::DistinctSibling);
        }
        if scan.ineligible.iter().any(|write| {
            spans_overlap(load.phys_start, load.phys_end, write.phys_start, write.phys_end)
        }) {
            conflicts.insert(Missing::IneligibleOverlap);
        }
        for source in &load.sources {
            let mut site = Site::new(
                source,
                load.key.va_start,
                load.phys_start,
                load.phys_end,
                Some((load.key.rom_start, load.key.rom_end)),
            );
            site.missing.clone_from(&conflicts);
            site.inspect(scan, &index);
            by_start.entry(load.phys_start).or_default().push(site);
        }
    }
    for write in &scan.ineligible {
        let mut site = Site::new(
            &write.source,
            write.va_start,
            write.phys_start,
            write.phys_end,
            write.rom_span,
        );
        site.missing.insert(Missing::IneligibleWrite);
        by_start.entry(write.phys_start).or_default().push(site);
    }

    let mut pairs = 0;
    let groups = by_start
        .into_iter()
        .map(|(physical_start, mut sites)| {
            sites.sort_unstable();
            sites.dedup();
            pairs += sites.iter().filter(|site| site.missing.is_empty()).count();
            Group { physical_start, sites }
        })
        .collect();
    Outcome::Scanned {
        wrappers: scan.report.wrappers_verified,
        candidates: scan.all_candidates.len(),
        unresolved_calls: scan.potential_writes - sites,
        pairs,
        groups,
    }
}

impl Site {
    fn new(
        source: &CandidateSource,
        va_start: u32,
        physical_start: u32,
        physical_end: u32,
        rom_span: Option<(u32, u32)>,
    ) -> Self {
        let (call_pc, wrapper_va) = match *source {
            CandidateSource::DirectPiStartDma { call_pc, .. }
            | CandidateSource::DirectEPiStartDma { call_pc, .. } => (call_pc, None),
            CandidateSource::VerifiedWrapper {
                call_pc,
                wrapper_va,
                ..
            }
            | CandidateSource::VerifiedEPiWrapper {
                call_pc,
                wrapper_va,
                ..
            } => (call_pc, Some(wrapper_va)),
        };
        Self {
            call_pc,
            wrapper_va,
            va_start,
            va_end: va_start + (physical_end - physical_start),
            physical_end,
            rom_span,
            continuation_pc: call_pc + 8,
            target: None,
            missing: BTreeSet::new(),
        }
    }

    fn inspect(&mut self, scan: &BootScan, index: &DominatingChainIndex<'_>) {
        let pc = self.continuation_pc;
        if self.wrapper_va.is_none() {
            self.missing.insert(Missing::VerifiedWrapper);
        }
        let unique_return = index.call_blocks.get(&self.call_pc).is_some_and(|&pred| {
            index.in_edges.get(&pc).map(Vec::as_slice) == Some(&[(pred, true)])
        });
        if !unique_return || index.external_entries.contains(&pc) {
            self.missing.insert(Missing::UniqueContinuation);
        }
        if !safe_delay(scan, index, self.call_pc) {
            self.missing.insert(Missing::WrapperDelay);
        }
        let Some(&block) = index.call_blocks.get(&pc) else {
            self.missing.insert(Missing::ImmediateDirectCall);
            return;
        };
        let call = &scan.cfg.blocks[block];
        let BlockTerminator::Call { target, .. } = call.terminator else {
            unreachable!("call index contains only direct calls")
        };
        if call.start_va != pc {
            self.missing.insert(Missing::UniqueContinuation);
        }
        if !safe_delay(scan, index, pc) {
            self.missing.insert(Missing::TransferDelay);
        }
        self.target = Some(target);
        // A shorter replacement cannot supply a target in an old image's tail.
        if target < self.va_start || target.checked_add(4).is_none_or(|end| end > self.va_end) {
            self.missing.insert(Missing::TargetInWrite);
        }
    }
}

fn safe_delay(scan: &BootScan, index: &DominatingChainIndex<'_>, pc: u32) -> bool {
    let slot = pc + 4;
    if scan.cfg.word_class.get(&slot) != Some(&WordClass::ProvenCode)
        || index.external_entries.contains(&slot)
        || index.in_edges.contains_key(&slot)
        || scan.cfg.unsupported_delay_entries.iter().any(|entry| entry.entry_va == slot)
    {
        return false;
    }
    // Both PCs came from call_blocks, which requires a proven call and slot.
    // Allow only non-trapping register setup that preserves the stack and link registers.
    let Some(&word) = slot.checked_sub(scan.boot_va_start)
        .and_then(|offset| scan.boot_words.get((offset / 4) as usize))
    else {
        return false;
    };
    match decode(word) {
        Instruction::Nop => true,
        Instruction::Addiu { rt, .. } | Instruction::Lui { rt, .. } | Instruction::Ori { rt, .. } => {
            !matches!(rt, 29 | 31)
        }
        Instruction::Addu { rd, .. } | Instruction::Or { rd, .. } => !matches!(rd, 29 | 31),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::shared_slot_fixture;
    use super::*;

    fn fixture() -> BootScan {
        let (rom, db) = shared_slot_fixture(|_| {});
        collect_boot_loads(&rom, &db).unwrap()
    }

    fn groups(scan: &BootScan) -> Vec<Group> {
        match analyze(scan, MAX_SITES, MAX_GROUPS) {
            Outcome::Scanned { groups, .. } => groups,
            other => panic!("unexpected outcome {other:?}"),
        }
    }

    #[test]
    fn pairs_each_call_site_without_admitting_shared_images() {
        let (rom, mut db) = shared_slot_fixture(|_| {});
        let diagnostic = diagnose_boot_pi_dma_pairs(&rom, &db);
        let Outcome::Scanned {
            groups, candidates, pairs, ..
        } = diagnostic.outcome
        else {
            panic!("expected a complete scan");
        };
        assert_eq!((groups.len(), candidates, pairs), (1, 2, 3));
        let sites = &groups[0].sites;
        assert_eq!(groups[0].physical_start, 0x0020_0000);
        assert_eq!(sites[0].rom_span, sites[2].rom_span);
        assert_eq!(sites[1].rom_span, Some((0x0010_0000, 0x0010_0800)));
        assert_eq!(sites[1].target, Some(0x8020_0040));
        assert!(sites.windows(2).all(|w| w[0].call_pc < w[1].call_pc));
        let report = scan_boot_pi_dma_banks(&rom, &mut db);
        assert_eq!((report.overlapping_candidates_withheld, report.admitted_banks), (2, 0));
        assert_eq!(db.proven_rom_mappings().len(), 1);
    }

    fn edited(edit: impl FnOnce(&mut Vec<u32>)) -> BootScan {
        let (rom, db) = shared_slot_fixture(edit);
        collect_boot_loads(&rom, &db).unwrap()
    }

    #[test]
    fn assembled_continuation_must_be_unique_and_immediate() {
        // Add another predecessor into the first intact continuation.
        let extra = edited(|entry| entry.extend([0x0800_0106, 0]));
        let sites = groups(&extra);
        assert_eq!(sites[0].sites[0].target, Some(0x8020_0000));
        assert!(sites[0].sites[0].missing.contains(&Missing::UniqueContinuation));

        let gap = edited(|entry| entry.insert(6, 0));
        assert!(groups(&gap)[0].sites[0].missing.contains(&Missing::ImmediateDirectCall));
        let intervening = edited(|entry| {
            entry.splice(6..6, [0x0c00_0340, 0]); // jal boot return stub
        });
        assert!(groups(&intervening)[0].sites[0].missing.contains(&Missing::TargetInWrite));

        let store = edited(|entry| entry[7] = 0xac80_0000);
        assert!(groups(&store)[0].sites[0].missing.contains(&Missing::TransferDelay));
    }

    #[test]
    fn assembled_boot_alias_write_blocks_all_sites_and_unknown_size_is_counted() {
        // KSEG1 write covering the first transfer's delay word in KSEG0.
        let scan = edited(|entry| {
            entry[18] = 0x3c05_a000;
            entry[19] = 0x34a5_041c;
            entry[21] = 0x3406_0004;
        });
        let sites = groups(&scan);
        assert!(sites[0].sites[0].missing.contains(&Missing::IneligibleWrite));
        assert!(sites[1].sites.iter().all(|site| site.missing.contains(&Missing::BootCodeWrite)));

        let unknown = edited(|entry| entry[21] = 0x0200_3021); // addu a2, s0, zero
        let unresolved = |scan| match analyze(scan, MAX_SITES, MAX_GROUPS) {
            Outcome::Scanned { unresolved_calls, .. } => unresolved_calls,
            _ => panic!("expected complete scan"),
        };
        assert_eq!(unresolved(&unknown), unresolved(&fixture()) + 1);
    }

    #[test]
    fn rejects_alternate_entry_intervening_call_and_indirect_transfer() {
        let mut scan = fixture();
        let pc = groups(&scan)[0].sites[0].continuation_pc;
        scan.boot_roots.push(pc);
        assert!(groups(&scan)[0].sites[0].missing.contains(&Missing::UniqueContinuation));
        scan.boot_roots.pop();
        scan.boot_roots.push(pc + 4);
        assert!(groups(&scan)[0].sites[0].missing.contains(&Missing::TransferDelay));
        scan.boot_roots.pop();
        let block = scan.cfg.blocks.iter().position(|b| b.start_va == pc).unwrap();
        scan.cfg.blocks[block].terminator = BlockTerminator::Call {
            target: scan.boot_va_start,
            next: pc + 8,
        };
        assert!(groups(&scan)[0].sites[0].missing.contains(&Missing::TargetInWrite));
        scan.cfg.blocks[block].terminator = BlockTerminator::ResolvedIndirect {
            targets: vec![0x8020_0000],
            via_call: true,
        };
        assert!(groups(&scan)[0].sites[0].missing.contains(&Missing::ImmediateDirectCall));
        scan.cfg.blocks[block].terminator = BlockTerminator::Tail { target: pc };
        assert!(groups(&scan)[0].sites[0].missing.contains(&Missing::UniqueContinuation));
    }

    #[test]
    fn rejects_delay_slot_clobbers_and_stale_tail_targets() {
        let mut scan = fixture();
        let group = groups(&scan).pop().unwrap();
        let pc = group.sites[1].continuation_pc;
        let index = ((pc - scan.boot_va_start) / 4) as usize;
        scan.boot_words[index - 1] = 0x341f_0000; // ori ra, zero, 0
        scan.boot_words[index + 1] = 0xac80_0000; // sw zero, 0(a0)
        let sites = groups(&scan);
        assert!(sites[0].sites[1].missing.contains(&Missing::WrapperDelay));
        assert!(sites[0].sites[1].missing.contains(&Missing::TransferDelay));
        let mut scan = fixture();
        let block = scan.cfg.blocks.iter().position(|b| b.start_va == pc).unwrap();
        for target in [0x8020_0800, 0x8020_1000, 0x801f_fffc] {
            scan.cfg.blocks[block].terminator = BlockTerminator::Call { target, next: pc + 8 };
            assert!(groups(&scan)[0].sites[1].missing.contains(&Missing::TargetInWrite));
        }
    }

    #[test]
    fn keeps_aliases_partial_and_ineligible_writes_visible() {
        let mut scan = fixture();
        let mut alias = scan.all_candidates[0].clone();
        alias.key.va_start += 0x2000_0000;
        alias.key.va_end += 0x2000_0000;
        scan.potential_writes += alias.sources.len();
        scan.all_candidates.push(alias);
        let sites = groups(&scan);
        assert!(sites[0].sites.iter().all(|s| s.missing.contains(&Missing::PhysicalAlias)));

        let mut partial = scan.all_candidates.pop().unwrap();
        partial.key.va_start += 4;
        partial.phys_start += 4;
        scan.all_candidates.push(partial);
        let sites = groups(&scan);
        assert_eq!(sites.len(), 2);
        assert!(sites
            .iter()
            .flat_map(|g| &g.sites)
            .all(|s| s.missing.contains(&Missing::PartialOverlap)));

        let write = scan.all_candidates.pop().unwrap();
        scan.ineligible.push(IneligibleWrite {
            phys_start: write.phys_start,
            phys_end: write.phys_end,
            va_start: write.key.va_start,
            rom_span: None,
            source: write.sources[0].clone(),
        });
        let sites = groups(&scan);
        assert!(sites[0].sites.iter().all(|s| s.missing.contains(&Missing::IneligibleOverlap)));
        assert!(sites[1].sites[0].missing.contains(&Missing::IneligibleWrite));
    }

    #[test]
    fn raw_pi_call_cannot_stand_in_for_a_wrapper() {
        let mut scan = fixture();
        let load = &mut scan.all_candidates[0];
        let CandidateSource::VerifiedWrapper { call_pc, os_pi_start_dma, .. } = load.sources[0]
        else {
            panic!("expected a wrapper");
        };
        load.sources[0] = CandidateSource::DirectPiStartDma { call_pc, os_pi_start_dma };
        let sites = groups(&scan);
        let site = sites[0].sites.iter().find(|s| s.call_pc == call_pc).unwrap();
        assert!(site.missing.contains(&Missing::VerifiedWrapper));
    }

    #[test]
    fn ordering_is_canonical_and_caps_never_return_partial_pairs() {
        let mut scan = fixture();
        let expected = serde_json::to_vec(&analyze(&scan, 3, 1)).unwrap();
        scan.all_candidates.reverse();
        for load in &mut scan.all_candidates {
            load.sources.reverse();
        }
        assert_eq!(expected, serde_json::to_vec(&analyze(&scan, 3, 1)).unwrap());
        for (sites, groups) in [(2, 1), (3, 0)] {
            assert!(matches!(
                analyze(&scan, sites, groups),
                Outcome::LimitExceeded { sites: 3, groups: 1 }
            ));
        }
        scan.all_candidates.retain(|load| load.sources.len() == 2);
        assert!(groups(&scan)[0]
            .sites
            .iter()
            .all(|s| s.missing.contains(&Missing::DistinctSibling)));
    }
}
