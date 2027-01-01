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
//! verifies the live words before the turn starts. After each load or store,
//! it rechecks the remaining words if a write could have reached them. A
//! store into an active image needs no extra block boundary. Overlays never
//! shorten a dynamic block or hold an address of the resident bank's proven code.

use super::*;
use fn64_cpu_runtime::{
    CodeBank, CodeOrigin, DirectMappedSpan, GeneratedBankFn, PhysicalInvalidationRangeV1,
    PrecompiledGeneration, PrecompiledGenerationBackingV1, PrecompiledShard,
};
use std::ops::Range;

/// One immutable code image and the native runner compiled from it.
#[derive(Clone)]
pub struct GeneratedBankV1 {
    pub code: CodeBank,
    pub runner: GeneratedBankFn,
    pub artifact: ProgramArtifactIdentity,
    pub origin: CodeOrigin,
}

/// The overlay images linked beside one resident bank.
pub struct GeneratedOverlaysV1 {
    pub resident: GeneratedBankV1,
    /// Contiguous direct-mapped images. They may share a load address.
    pub images: Vec<GeneratedBankV1>,
    /// Sorted code in the resident bank that discovery did not prove. The
    /// dynamic lane runs through it as if it were not native, and it is not
    /// journaled: some of it may be data the guest writes.
    pub resident_gaps: Vec<Range<u32>>,
}

/// What an install remembers about the overlays it adopted.
pub(super) struct AdoptedOverlays {
    /// Sorted.
    banks: Vec<BankId>,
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

/// The words of `generation`'s image and the storage they are compared with.
/// `None` unless it is a one-shard direct-mapped image, as every image staged
/// here is.
fn image_and_live<'a>(
    generation: &PrecompiledGeneration,
    evidence: &'a BlockProgramEvidenceSnapshot,
    storage: &'a [u8],
) -> Option<(&'a [u32], &'a [u8])> {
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
    Some((words, storage.get(start..start + len)?))
}

/// Index of a word of `generation`'s image that live memory contradicts,
/// searching from the previous witness and wrapping.
fn differing_word(
    generation: &PrecompiledGeneration,
    evidence: &BlockProgramEvidenceSnapshot,
    mem: &Rdram<'_>,
    witness: Option<usize>,
) -> Option<usize> {
    let (words, live) = image_and_live(generation, evidence, mem.as_slice())?;
    let differs = |&index: &usize| {
        !fn64_cpu_runtime::storage_holds_words(&live[index * 4..][..4], &words[index..=index])
    };
    let Some(from) = witness else {
        // The initial search runs inside the activation timer.
        return (0..words.len()).find(differs);
    };
    if differs(&from) {
        return Some(from);
    }
    // A changed witness needs another scan. The common one-word check
    // above never reads the clock.
    crate::task_dispatch::measure_native_image(|| {
        (from + 1..words.len()).chain(0..from).find(differs)
    })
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

    /// Retire every active image that `storage` contradicts, after a copy that
    /// declared only the changes the mutation journal watches. The journal does
    /// not watch the images.
    pub(super) fn retire_changed_images(
        &self,
        catalog: &mut BackedPrecompiledGenerationCatalogV1,
        evidence: &BlockProgramEvidenceSnapshot,
        storage: &[u8],
    ) {
        let active_indices = catalog.active_generation_indices();
        if active_indices.is_empty() {
            return;
        }
        let generations = catalog.generations();
        let mut changed = Vec::new();
        for idx in active_indices {
            let generation = &generations[idx];
            if image_and_live(generation, evidence, storage)
                .is_none_or(|(words, live)| !fn64_cpu_runtime::storage_holds_words(live, words))
            {
                let start = direct_rdram_physical_address(generation.image_start().get())
                    .expect("adopted images are direct-mapped");
                changed.push((
                    start,
                    start + (generation.image_end().get() - generation.image_start().get()),
                ));
            }
        }
        if !changed.is_empty() {
            fn64_cpu_runtime::request_native_image_lookup();
            for (start, end) in changed {
                catalog
                    .invalidate_physical_write(start, end)
                    .unwrap_or_else(|error| panic!("retiring a changed overlay image: {error}"));
            }
            super::sync_active_native_image_ranges(catalog);
        }
    }

    /// Whether a static span has to be journaled as resident code.
    pub(super) fn journals(&self, bank: BankId, start: GuestPc) -> bool {
        self.banks.binary_search(&bank).is_err() && !self.in_resident_gap(start.get())
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(super) fn only_resident(&self, range: Range<u32>) -> bool {
        self.banks.is_empty()
            && !self
                .resident_gaps
                .iter()
                .any(|gap| gap.start < range.end && range.start < gap.end)
    }

    pub(super) fn in_resident_gap(&self, pc: u32) -> bool {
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
            }) => false,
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
            *witness = differing_word(generation, evidence, mem, Some(*witness))?;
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
            if let Some(word) = differing_word(generation, evidence, mem, None) {
                known.witnesses.insert(generation.id(), word);
            }
        }
    }
}

/// Why an install left the staged overlays to the dynamic lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SkippedStage {
    /// Whatever the images decline needs the dynamic lane.
    NoDynamicRuntime,
    OtherEntryBank,
    OtherResidentArtifact,
    InstallHasGenerations,
}

impl SkippedStage {
    pub(super) fn of(
        staged: &GeneratedOverlaysV1,
        resolver: &CatalogResolverInstallV1,
        generations: &BackedPrecompiledGenerationCatalogV1,
    ) -> Option<Self> {
        let entry = resolver.entry().bank;
        let banks = &resolver.program_evidence().banks;
        let installed = banks.iter().find(|bank| bank.id == entry);
        if cfg!(not(feature = "dynamic-mapped-runtime")) {
            Some(Self::NoDynamicRuntime)
        } else if staged.resident.code.id() != entry {
            Some(Self::OtherEntryBank)
        } else if installed.map(|bank| bank.runner_artifact_identity)
            != Some(staged.resident.artifact)
        {
            Some(Self::OtherResidentArtifact)
        } else if !generations.generations().is_empty() {
            Some(Self::InstallHasGenerations)
        } else {
            None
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
    if staged.images.is_empty() && staged.resident_gaps.is_empty() {
        // Nothing to run natively, and nothing that the dynamic lane must run.
        return Ok((resolver, generations));
    }
    if let Some(reason) = SkippedStage::of(&staged, &resolver, &generations) {
        eprintln!(
            "[fn64-abi] {} compiled overlay images and {} resident gaps are not used: {reason:?}",
            staged.images.len(),
            staged.resident_gaps.len()
        );
        return Ok((resolver, generations));
    }
    let entry = resolver.entry();

    let staged_image_count = staged.images.len() as u64;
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
                GeneratedBankRunner::new_with_artifact_identity(id, bank.runner, bank.artifact)
                    .with_origin(bank.origin),
            )
            .unwrap_or_else(|error| panic!("registering generated bank {id}: {error}"));
    }
    program.set_resident_gaps(entry.bank, staged.resident_gaps.clone());
    fn64_cpu_runtime::record_staged_images(staged_image_count);
    let budget = resolver.program.budget();
    let program = CatalogBlockProgramV1::new(program, entry, budget)
        .unwrap_or_else(|error| panic!("closing the generated overlay program: {error}"));
    let overlays = AdoptedOverlays {
        backing: generations.physical_invalidation_ranges(),
        banks: generations.reserved_banks().to_vec(),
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
        let span = DirectMappedSpan::new(start, end.get() - start.get()).unwrap_or_else(|error| {
            panic!("generated overlay {bank} at {start}..{end} is not direct-mapped: {error}")
        });
        // Nothing outside the digested image can change which code this is, so
        // the generation owns no wider arena.
        catalog.register(
            PrecompiledGeneration::new(
                id,
                start,
                end,
                start,
                end,
                digest.finalize().into(),
                vec![PrecompiledShard::new(bank, start, end)?],
            )?
            .with_origin(image.origin),
        )?;
        let backing = PrecompiledGenerationBackingV1::new(id, vec![span.to_backed_executable_span()])
            .unwrap_or_else(|error| panic!("backing generated overlay {bank}: {error}"));
        backings.push(backing);
    }
    Ok(BackedPrecompiledGenerationCatalogV1::new(catalog, backings)
        .unwrap_or_else(|error| panic!("closing the generated overlay catalog: {error}")))
}
