//! Registration seam between a generated driver's overlay banks and
//! [`BackedPrecompiledGenerationCatalogV1`].
//!
//! The boot host builds its install from the resident bank alone. A generated
//! driver stages the overlay banks it linked on the emulation thread first,
//! and the next [`CatalogGenerationInstallV1`] whose entry bank carries the
//! same artifact identity adopts them. Each bank becomes one generation:
//! SHA-256 of the live image selects it, a write to that image retires it, and
//! a live image matching no generation runs in the dynamic-mapped runtime.
//!
//! Which lane runs an overlay must not change guest time. Every staged runner
//! verifies each live word before executing it, so a store into an active
//! image needs no block boundary, and overlays never shorten a dynamic block.

use super::*;
use fn64_cpu_runtime::{
    BackedExecutableSpanV1, CodeBank, GeneratedBankFn, PhysicalInvalidationRangeV1,
    PrecompiledGeneration, PrecompiledGenerationBackingV1, PrecompiledShard,
};
use std::ops::Range;

/// One immutable code image and the native runner compiled from it.
#[derive(Clone)]
pub struct GeneratedBankV1 {
    pub code: CodeBank,
    pub runner: GeneratedBankFn,
    pub artifact: ProgramArtifactIdentity,
}

/// The overlay images linked beside one resident bank.
pub struct GeneratedOverlaysV1 {
    pub resident: GeneratedBankV1,
    /// Contiguous direct-mapped images. They may share a load address.
    pub images: Vec<GeneratedBankV1>,
    /// Resident code that `images` took out of the resident bank because an
    /// overlay loads over it. The dynamic lane still ends a block before it.
    pub resident_entries: Vec<Range<u32>>,
    /// Sorted code in the resident bank that discovery did not prove. The
    /// dynamic lane runs through it as if it were not native, and it is not
    /// journaled: some of it may be data the guest writes.
    pub resident_gaps: Vec<Range<u32>>,
}

/// What an install remembers about the overlays it adopted.
pub(super) struct AdoptedOverlays {
    /// Sorted.
    banks: Vec<BankId>,
    #[cfg(feature = "dynamic-mapped-runtime")]
    resident_entries: Vec<Range<u32>>,
    resident_gaps: Vec<Range<u32>>,
    /// Sorted and disjoint.
    backing: Vec<PhysicalInvalidationRangeV1>,
    known_misses: RefCell<Option<KnownMisses>>,
}

thread_local! {
    static STAGED: RefCell<Option<GeneratedOverlaysV1>> = const { RefCell::new(None) };
}

/// Why each generation that failed its digest still cannot match: the index of
/// one image word that differs in live memory. While it differs, a transfer
/// into the image costs one load instead of a hash of the whole image.
struct KnownMisses {
    witnesses: BTreeMap<GenerationId, usize>,
    last: GenerationLookupError,
}

fn candidates(
    catalog: &BackedPrecompiledGenerationCatalogV1,
    pc: GuestPc,
) -> impl Iterator<Item = &PrecompiledGeneration> {
    catalog
        .generations()
        .iter()
        .filter(move |generation| generation.image_start() <= pc && pc < generation.image_end())
}

/// Index of a word of `generation`'s image that live memory contradicts,
/// searching from `from` and wrapping. Only a one-shard direct-mapped image,
/// which is every image staged here, can be compared.
fn differing_word(
    generation: &PrecompiledGeneration,
    evidence: &BlockProgramEvidenceSnapshot,
    mem: &Rdram<'_>,
    from: usize,
) -> Option<usize> {
    let [shard] = generation.shards() else {
        return None;
    };
    let index = evidence
        .banks
        .binary_search_by_key(&shard.bank(), |bank| bank.id)
        .ok()?;
    let len = (generation.image_end().get() - generation.image_start().get()) as usize;
    let words = evidence.banks[index].spans.first()?.words.get(..len / 4)?;
    let start = direct_rdram_physical_address(generation.image_start().get())? as usize;
    let live = mem.as_slice().get(start..start + len)?;
    let differs = |&index: &usize| {
        let live = live[index * 4..index * 4 + 4].try_into().unwrap();
        // RDRAM storage keeps each guest word in little-endian byte lanes.
        u32::from_le_bytes(live) != words[index]
    };
    (from..words.len()).chain(0..from).find(differs)
}

impl AdoptedOverlays {
    /// Whether a write may retire an image. Every guest store is asked about,
    /// and nearly all of them land elsewhere.
    pub(super) fn backs(&self, physical_start: u32, physical_end: u32) -> bool {
        let after = self
            .backing
            .partition_point(|range| range.physical_start() < physical_end);
        after > 0 && physical_start < self.backing[after - 1].physical_end()
    }

    /// Whether a static span has to be journaled as resident code.
    pub(super) fn journals(&self, bank: BankId, start: GuestPc) -> bool {
        self.banks.binary_search(&bank).is_err() && !self.in_resident_gap(start.get())
    }

    fn in_resident_gap(&self, pc: u32) -> bool {
        let after = self.resident_gaps.partition_point(|gap| gap.start <= pc);
        after > 0 && pc < self.resident_gaps[after - 1].end
    }

    /// Whether the dynamic lane ends a block before `pc`, given what the live
    /// program resolves there. Matching, missing or absent overlays are all
    /// the same answer: only resident code counts.
    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn ends_dynamic_block(
        &self,
        catalog: &BackedPrecompiledGenerationCatalogV1,
        resolved: Result<Option<ExecutionKey>, CpuFault>,
        pc: GuestPc,
    ) -> bool {
        match resolved {
            Ok(None) => false,
            Ok(Some(entry)) if !catalog.contains_reserved_bank(entry.bank) => {
                !self.in_resident_gap(pc.get())
            }
            Ok(Some(_))
            | Err(CpuFault {
                kind: CpuFaultKind::NoActiveGeneration,
                ..
            }) => self
                .resident_entries
                .iter()
                .any(|entries| entries.contains(&pc.get())),
            Err(_) => true,
        }
    }

    /// The last miss, if every image containing `pc` provably still mismatches.
    pub(super) fn known_miss(
        &self,
        catalog: &BackedPrecompiledGenerationCatalogV1,
        evidence: &BlockProgramEvidenceSnapshot,
        pc: GuestPc,
        mem: &Rdram<'_>,
    ) -> Option<GenerationLookupError> {
        let mut known = self.known_misses.borrow_mut();
        let known = known.as_mut()?;
        let mut any = false;
        for generation in candidates(catalog, pc) {
            let witness = known.witnesses.get_mut(&generation.id())?;
            *witness = differing_word(generation, evidence, mem, *witness)?;
            any = true;
        }
        any.then_some(known.last)
    }

    pub(super) fn remember_miss(
        &self,
        catalog: &BackedPrecompiledGenerationCatalogV1,
        evidence: &BlockProgramEvidenceSnapshot,
        pc: GuestPc,
        mem: &Rdram<'_>,
        miss: GenerationLookupError,
    ) {
        if !matches!(
            miss,
            GenerationLookupError::AotMiss(_) | GenerationLookupError::NoGenerationMatched { .. }
        ) {
            return;
        }
        let mut known = self.known_misses.borrow_mut();
        let known = known.get_or_insert(KnownMisses {
            witnesses: BTreeMap::new(),
            last: miss,
        });
        known.last = miss;
        for generation in candidates(catalog, pc) {
            if let Some(word) = differing_word(generation, evidence, mem, 0) {
                known.witnesses.insert(generation.id(), word);
            }
        }
    }
}

/// Stage `overlays` for the next install on this thread, replacing any
/// earlier stage. The resident artifact identity must cover the overlays too:
/// it is what binds the two together.
pub fn stage_generated_overlays_v1(overlays: GeneratedOverlaysV1) {
    STAGED.with(|staged| *staged.borrow_mut() = Some(overlays));
}

pub(super) fn adopt_staged(
    resolver: CatalogResolverInstallV1,
    generations: BackedPrecompiledGenerationCatalogV1,
) -> Result<
    (
        CatalogResolverInstallV1,
        BackedPrecompiledGenerationCatalogV1,
    ),
    GenerationCatalogError,
> {
    // Taken even on a mismatch, so a stage never outlives the boot it was for.
    let Some(staged) = STAGED.with(|staged| staged.borrow_mut().take()) else {
        return Ok((resolver, generations));
    };
    let entry = resolver.entry();
    let installed = resolver
        .program_evidence()
        .banks
        .iter()
        .find(|bank| bank.id == entry.bank)
        .map(|bank| bank.runner_artifact_identity);
    if staged.resident.code.id() != entry.bank
        || installed != Some(staged.resident.artifact)
        || !generations.generations().is_empty()
    {
        return Ok((resolver, generations));
    }

    let generations = generation_catalog(&staged.images)?;
    let mut program = BlockProgram::new();
    // The staged program cannot see the replaced program's history setting.
    // Complete history grows for the life of the session, so leave it off.
    program.set_execution_destination_history_enabled(false);
    for bank in std::iter::once(staged.resident).chain(staged.images) {
        let id = bank.code.id();
        program
            .register(
                bank.code,
                GeneratedBankRunner::new_with_artifact_identity(id, bank.runner, bank.artifact),
            )
            .unwrap_or_else(|error| panic!("registering generated bank {id}: {error}"));
    }
    let budget = resolver.program.budget();
    let program = CatalogBlockProgramV1::new(program, entry, budget)
        .unwrap_or_else(|error| panic!("closing the generated overlay program: {error}"));
    let overlays = AdoptedOverlays {
        backing: generations.physical_invalidation_ranges(),
        banks: generations.reserved_banks().to_vec(),
        #[cfg(feature = "dynamic-mapped-runtime")]
        resident_entries: staged.resident_entries,
        resident_gaps: staged.resident_gaps,
        known_misses: RefCell::new(None),
    };
    Ok((resolver.with_overlays(program, overlays), generations))
}

fn generation_catalog(
    images: &[GeneratedBankV1],
) -> Result<BackedPrecompiledGenerationCatalogV1, GenerationCatalogError> {
    let mut catalog = PrecompiledGenerationCatalog::new();
    let mut backings = Vec::with_capacity(images.len());
    for image in images {
        let bank = image.code.id();
        let (start, end) = (image.code.vram_start(), image.code.vram_end());
        let mut digest = sha2::Sha256::new();
        for word in image.code.spans().iter().flat_map(|span| span.words()) {
            digest.update(word.to_be_bytes());
        }
        let id = GenerationId::new(bank.get());
        // Nothing outside the digested image can change which code this is, so
        // the generation owns no wider arena.
        catalog.register(PrecompiledGeneration::new(
            id,
            start,
            end,
            start,
            end,
            digest.finalize().into(),
            vec![PrecompiledShard::new(bank, start, end)?],
        )?)?;
        let physical = direct_rdram_physical_address(start.get())
            .unwrap_or_else(|| panic!("generated overlay {bank} at {start} is not direct-mapped"));
        let backing = BackedExecutableSpanV1::new(start, physical, end.get() - start.get())
            .and_then(|span| PrecompiledGenerationBackingV1::new(id, vec![span]))
            .unwrap_or_else(|error| panic!("backing generated overlay {bank}: {error}"));
        backings.push(backing);
    }
    Ok(BackedPrecompiledGenerationCatalogV1::new(catalog, backings)
        .unwrap_or_else(|error| panic!("closing the generated overlay catalog: {error}")))
}
