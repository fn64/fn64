//! Generational boot capture: executed code a later load or unpack replaces is
//! kept as the bank it was, under bounded caps.

use super::{
    executed_span_drafts, trim_in_boot_leading_non_code_prefix, BootBackingView,
    BootCaptureBankV1, BootCaptureError, BootImageContext, DraftCapturedBank, ExecutedObservation,
    PhysicalSpan, RdramPhysAddr, WordBitmap, LOW_MEM_EXCEPTION_PAGE_END,
    MAX_BOOT_CAPTURE_RDRAM_BYTES, RDRAM_WORDS,
};
use fn64_cpu_runtime::Rdram;
use std::collections::{BTreeMap, BTreeSet};

/// Generations that may hold one 4 KiB physical page.
pub const MAX_GENERATIONS_PER_PAGE: usize = 8;
/// Superseded banks, and banks past generation zero, one capture may hold.
pub const MAX_TOTAL_GENERATIONS: usize = 32;
/// Past word values kept before the first prune.
const PRUNE_PAST_WORDS_AT: usize = 1 << 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationCap {
    PerPage,
    Total,
}

pub(super) fn captured_bank_name(va_start: u32, generation: u32) -> String {
    if generation == 0 {
        format!("boot_capture_{va_start:08x}")
    } else {
        format!("boot_capture_{va_start:08x}_g{generation}")
    }
}

pub(super) fn check_generation_caps<'a>(
    banks: impl IntoIterator<Item = &'a BootCaptureBankV1>,
) -> Result<(), BootCaptureError> {
    let exceeded = |cap, physical_address| BootCaptureError::GenerationCapExceeded {
        cap,
        physical_address,
    };
    let mut later = 0;
    let mut pages: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for bank in banks {
        if bank.generation != 0 {
            later += 1;
            if later > MAX_TOTAL_GENERATIONS {
                return Err(exceeded(GenerationCap::Total, bank.physical_start));
            }
        }
        let last = bank.physical_start + (bank.va_end - bank.va_start) - 1;
        for page in (bank.physical_start >> 12)..=(last >> 12) {
            let generations = pages.entry(page).or_default();
            generations.insert(bank.generation);
            if generations.len() > MAX_GENERATIONS_PER_PAGE {
                return Err(exceeded(GenerationCap::PerPage, page << 12));
            }
        }
    }
    Ok(())
}

/// Entry points seen in non-boot code, each dropped once its word changes.
#[derive(Default)]
pub(super) struct ObservedRoots {
    addresses: BTreeSet<u32>,
    by_word: BTreeSet<(u32, u32)>,
}

impl ObservedRoots {
    pub(super) fn insert(&mut self, address: u32, physical: u32) {
        self.addresses.insert(address);
        self.by_word.insert((physical, address));
    }

    pub(super) fn addresses(&self) -> &BTreeSet<u32> {
        &self.addresses
    }

    /// The entry points on words `keep` accepts.
    fn on_words(&self, keep: impl Fn(u32) -> bool) -> BTreeSet<u32> {
        self.by_word
            .iter()
            .filter(|&&(physical, _)| keep(physical))
            .map(|&(_, address)| address)
            .collect()
    }

    fn forget_word(&mut self, physical: u32) {
        while let Some(&root) = self.by_word.range((physical, 0)..=(physical, u32::MAX)).next() {
            self.by_word.remove(&root);
            self.addresses.remove(&root.1);
        }
    }
}

fn same_image(a: &BootCaptureBankV1, b: &BootCaptureBankV1) -> bool {
    a.va_start == b.va_start && a.physical_start == b.physical_start && a.bytes == b.bytes
}

fn overlaps(a: &BootCaptureBankV1, b: &BootCaptureBankV1) -> bool {
    let physical_end = |bank: &BootCaptureBankV1| bank.physical_start + (bank.va_end - bank.va_start);
    (a.va_start < b.va_end && b.va_start < a.va_end)
        || (a.physical_start < physical_end(b) && b.physical_start < physical_end(a))
}

fn merge_roots(into: &mut Vec<u32>, from: &[u32]) {
    into.extend_from_slice(from);
    into.sort_unstable();
    into.dedup();
}

fn word(physical: u32) -> std::ops::Range<usize> {
    physical as usize..physical as usize + 4
}

/// A value a word held while captured code ran: what a run at boundary `t` saw
/// for `from < t <= until`.
struct PastWord {
    from: u32,
    until: u32,
    value: [u8; 4],
}

/// When each RDRAM word was written and changed, and the values captured code
/// ran beside before the changes. Enough to rebuild RDRAM as any live executed
/// word last saw it. Boundaries count from 1; 0 means never.
struct WordHistory {
    written_at: Vec<u32>,
    changed_at: Vec<u32>,
    past: BTreeMap<u32, Vec<PastWord>>,
    past_len: usize,
    prune_at: usize,
}

impl WordHistory {
    fn new() -> Self {
        Self {
            written_at: vec![0; RDRAM_WORDS],
            changed_at: vec![0; RDRAM_WORDS],
            past: BTreeMap::new(),
            past_len: 0,
            prune_at: PRUNE_PAST_WORDS_AT,
        }
    }

    fn written(&mut self, physical: u32, boundary: u32) {
        let at = &mut self.written_at[physical as usize >> 2];
        if *at == 0 {
            *at = boundary;
        }
    }

    /// `value` gives way at `boundary`. It is kept only if captured code ran
    /// while the word held it.
    fn changed(&mut self, physical: u32, value: &[u8], boundary: u32, latest_run: u32) {
        let from = std::mem::replace(&mut self.changed_at[physical as usize >> 2], boundary);
        if latest_run > from {
            self.past.entry(physical).or_default().push(PastWord {
                from,
                until: boundary,
                value: value.try_into().expect("one word"),
            });
            self.past_len += 1;
        }
    }

    /// Whether a run at `run` saw the word as it is now. The boot copy holds
    /// its words before anything writes them; elsewhere a word first written
    /// since `run` was not there to run, even if the value written was zero.
    fn unchanged_since(&self, physical: u32, run: u32, boot_copy: PhysicalSpan) -> bool {
        let index = physical as usize >> 2;
        self.changed_at[index] < run
            && (self.written_at[index] < run
                || (boot_copy.start..boot_copy.end).contains(&physical))
    }

    /// Turn `image`, RDRAM now, into what a live word that last ran at `run` saw.
    fn rewind(&self, image: &mut [u8], run: u32) {
        for (index, _) in self
            .changed_at
            .iter()
            .enumerate()
            .filter(|&(_, &changed)| changed >= run)
        {
            let physical = (index as u32) << 2;
            let past = &self.past[&physical];
            let seen = &past[past.partition_point(|value| value.until < run)];
            image[word(physical)].copy_from_slice(&seen.value);
        }
    }

    fn written_before(&self, run: u32) -> WordBitmap {
        let mut written = WordBitmap::new();
        for (index, &at) in self.written_at.iter().enumerate() {
            if at != 0 && at < run {
                written.set(index);
            }
        }
        written
    }

    /// Drop the values no live word's last run saw. A later run cannot see
    /// them either, so memory stays bounded by what can still be asked for.
    fn prune(&mut self, executed_by_pa: &BTreeMap<u32, ExecutedObservation>) {
        if self.past_len < self.prune_at {
            return;
        }
        let runs: BTreeSet<u32> = executed_by_pa.values().map(|seen| seen.last_run).collect();
        self.past.retain(|_, values| {
            values.retain(|value| runs.range(value.from + 1..=value.until).next().is_some());
            !values.is_empty()
        });
        self.past_len = self.past.values().map(Vec::len).sum();
        self.prune_at = (2 * self.past_len).max(PRUNE_PAST_WORDS_AT);
    }
}

/// Physical words a span growing at another address delta may not enter.
#[derive(Clone, Copy)]
pub(super) struct Fence {
    physical: PhysicalSpan,
    /// The delta that may pass. `None` bars every span.
    delta: Option<i64>,
}

impl Fence {
    /// Whether growth from `anchor` at `delta` must stop before `next`. A span
    /// anchored inside the fence runs there now, so the fence is not its bound.
    pub(super) fn bars(self, next: RdramPhysAddr, anchor: RdramPhysAddr, delta: i64) -> bool {
        self.physical.contains(next)
            && !self.physical.contains(anchor)
            && self.delta != Some(delta)
    }

    /// Bars for everything but `span`.
    fn outside(span: PhysicalSpan) -> [Self; 2] {
        [(0, span.start), (span.end, MAX_BOOT_CAPTURE_RDRAM_BYTES)].map(|(start, end)| Self {
            physical: PhysicalSpan::try_new(start, end).expect("a span lies within RDRAM"),
            delta: None,
        })
    }
}

/// A bank executed code was in before a write replaced it.
struct Superseded {
    bank: BootCaptureBankV1,
    /// The physical words that ran in it.
    ran: BTreeSet<u32>,
}

impl Superseded {
    /// Whether `address` ran in this bank or entered it.
    fn ran_at(&self, address: u32) -> bool {
        let bank = &self.bank;
        (bank.va_start..bank.va_end).contains(&address)
            && (self.ran.contains(&(bank.physical_start + (address - bank.va_start)))
                || bank.seed_roots.binary_search(&address).is_ok())
    }

    fn holds_image_of(&self, draft: &DraftCapturedBank) -> bool {
        self.bank.va_start == draft.geometry.virtual_span.start
            && self.bank.physical_start == draft.geometry.physical.start
            && self.bank.bytes == draft.bytes
    }
}

/// Each superseded bank bounds a neighbor mapped elsewhere while `image` still
/// holds the code that ran in the bank, however the neighbor's own record of
/// having run has since been dropped.
fn fences_in(superseded: &[Superseded], image: &Rdram<'_>) -> Vec<Fence> {
    superseded
        .iter()
        .filter(|Superseded { bank, ran }| {
            ran.iter().all(|&pa| {
                let at = (pa - bank.physical_start) as usize;
                image.copy_physical_bytes(pa, 4) == bank.bytes[at..at + 4]
            })
        })
        .map(|Superseded { bank, .. }| {
            let end = bank.physical_start + (bank.va_end - bank.va_start);
            Fence {
                physical: PhysicalSpan::try_new(bank.physical_start, end)
                    .expect("a bank lies within RDRAM"),
                delta: Some(i64::from(bank.va_start) - i64::from(bank.physical_start)),
            }
        })
        .collect()
}

/// The banks executed code was in before a write replaced it.
pub(super) struct GenerationLedger {
    /// RDRAM as of the last instruction boundary, in storage layout.
    settled: Vec<u8>,
    history: WordHistory,
    /// The last boundary at which captured code ran.
    latest_run: u32,
    superseded: Vec<Superseded>,
    /// In-boot VA words overwritten relative to cold IPL3 ROM that were
    /// discarded by leading prefix trimming on superseded in-boot-shadow banks.
    trimmed_in_boot_overwrites: BTreeSet<u32>,
}

/// What one instruction boundary did.
pub(super) struct Boundary<'a> {
    /// Counts from 1.
    pub(super) number: u32,
    pub(super) ran_captured_code: bool,
    /// Every RDRAM word written, CPU stores and DMA alike.
    pub(super) written: &'a [u32],
    /// RDRAM after those writes.
    pub(super) rdram: &'a [u8],
}

impl GenerationLedger {
    pub(super) fn new(rdram: &[u8]) -> Self {
        Self {
            settled: rdram.to_vec(),
            history: WordHistory::new(),
            latest_run: 0,
            superseded: Vec::new(),
            trimmed_in_boot_overwrites: BTreeSet::new(),
        }
    }

    pub(super) fn trimmed_in_boot_overwrites(&self) -> &BTreeSet<u32> {
        &self.trimmed_in_boot_overwrites
    }

    pub(super) fn has_superseded(&self) -> bool {
        !self.superseded.is_empty()
    }

    pub(super) fn fences(&self, image: &Rdram<'_>) -> Vec<Fence> {
        fences_in(&self.superseded, image)
    }

    /// Whether `address` ran in a superseded bank holding other code than the
    /// live `draft`, and in none holding the draft's own image. Such a run
    /// says nothing about what the address holds in the draft.
    pub(super) fn ran_only_in_replaced_code(
        &self,
        draft: &DraftCapturedBank,
        address: u32,
    ) -> bool {
        let mut ran = self
            .superseded
            .iter()
            .filter(|kept| kept.ran_at(address))
            .peekable();
        ran.peek().is_some() && !ran.any(|kept| kept.holds_image_of(draft))
    }

    pub(super) fn word_changed(&self, physical: u32, rdram: &[u8]) -> bool {
        self.settled[word(physical)] != rdram[word(physical)]
    }

    pub(super) fn settled_word(&self, physical: u32) -> u32 {
        u32::from_le_bytes(self.settled[word(physical)].try_into().expect("one word"))
    }

    /// Fold in one boundary's writes. If they change executed code, first keep
    /// the span that code was in, as it stood when the code last ran.
    pub(super) fn settle(
        &mut self,
        boundary: Boundary<'_>,
        boot_ctx: BootImageContext<'_>,
        executed_by_pa: &mut BTreeMap<u32, ExecutedObservation>,
        roots: &mut ObservedRoots,
    ) -> Result<(), BootCaptureError> {
        let Boundary {
            number,
            ran_captured_code,
            written,
            rdram,
        } = boundary;
        let boot_phys = boot_ctx.boot_phys;
        debug_assert!(written.iter().all(|&pa| pa >= LOW_MEM_EXCEPTION_PAGE_END));
        if ran_captured_code {
            self.latest_run = number;
        }
        let changed: Vec<u32> = written
            .iter()
            .copied()
            .filter(|&pa| self.settled[word(pa)] != rdram[word(pa)])
            .collect();
        let replaced: BTreeSet<u32> = changed
            .iter()
            .copied()
            .filter(|pa| executed_by_pa.contains_key(pa))
            .collect();
        if !replaced.is_empty() {
            let spans: Vec<PhysicalSpan> = {
                let written = self.history.written_before(number);
                let backing = BootBackingView {
                    boot_va: boot_ctx.boot_va,
                    boot_phys: boot_ctx.boot_phys,
                    boot_rom_bytes: boot_ctx.boot_rom_bytes,
                    guest_written: &written,
                    boot_executed: boot_ctx.boot_executed,
                    boot_executed_max_pa: boot_ctx.boot_executed_max_pa,
                };
                let image = Rdram::new(&mut self.settled);
                let fences = fences_in(&self.superseded, &image);
                executed_span_drafts(
                    &image,
                    &backing,
                    executed_by_pa,
                    roots.addresses(),
                    &fences,
                    &mut self.trimmed_in_boot_overwrites,
                )?
                    .into_iter()
                    .map(|draft| draft.geometry.physical)
                    .filter(|span| replaced.range(span.start..span.end).next().is_some())
                    .collect()
            };
            for span in spans {
                // Each replaced word is unchanged since its own last run, so
                // RDRAM at the latest of those runs holds all of them as run.
                let ran_at = replaced
                    .range(span.start..span.end)
                    .filter_map(|pa| executed_by_pa.get(pa))
                    .map(|seen| seen.last_run)
                    .max()
                    .expect("a replaced word ran");
                // Code loaded into the span since then stays live.
                let ran: Vec<u32> = executed_by_pa
                    .range(span.start..span.end)
                    .map(|(&pa, _)| pa)
                    .filter(|&pa| self.history.unchanged_since(pa, ran_at, boot_phys))
                    .collect();
                let ran: BTreeMap<u32, ExecutedObservation> = ran
                    .into_iter()
                    .filter_map(|pa| executed_by_pa.remove_entry(&pa))
                    .collect();
                let mut then = self.settled.clone();
                self.history.rewind(&mut then, ran_at);
                let written = self.history.written_before(ran_at);
                let backing = BootBackingView {
                    boot_va: boot_ctx.boot_va,
                    boot_phys: boot_ctx.boot_phys,
                    boot_rom_bytes: boot_ctx.boot_rom_bytes,
                    guest_written: &written,
                    boot_executed: boot_ctx.boot_executed,
                    boot_executed_max_pa: boot_ctx.boot_executed_max_pa,
                };
                let roots =
                    roots.on_words(|pa| self.history.unchanged_since(pa, ran_at, boot_phys));
                // `ran` alone does not say where the neighbors begin, so the
                // rebuilt bank is also held to the span's present bounds.
                // Before fencing to the trimmed `span`, scan backwards across
                // contiguous guest-zeroed words at `ran_at` so a zeroed
                // resident word restored before or after supersession cannot
                // escape `trimmed_in_boot_overwrites`.
                let mut fences = {
                    let image = Rdram::new(&mut then);
                    fences_in(&self.superseded, &image)
                };
                {
                    let mut probe_pa = span.start;
                    while probe_pa >= boot_phys.start + 4 {
                        let prev_pa = probe_pa - 4;
                        if fences
                            .iter()
                            .any(|f| f.physical.start <= prev_pa && prev_pa < f.physical.end)
                        {
                            break;
                        }
                        if !backing.guest_written.get((prev_pa >> 2) as usize) {
                            break;
                        }
                        if then[word(prev_pa)] != [0, 0, 0, 0] {
                            break;
                        }
                        if prev_pa < boot_phys.end {
                            let boot_off = (prev_pa - boot_phys.start) as usize;
                            if let Some(cold_bytes) =
                                boot_ctx.boot_rom_bytes.get(boot_off..boot_off + 4)
                            {
                                let cold_word = u32::from_be_bytes(
                                    cold_bytes.try_into().expect("four-byte cold word"),
                                );
                                if cold_word != 0 {
                                    let va = boot_ctx.boot_va.start + (prev_pa - boot_phys.start);
                                    self.trimmed_in_boot_overwrites.insert(va);
                                }
                            }
                        }
                        probe_pa = prev_pa;
                    }
                }
                let image = Rdram::new(&mut then);
                fences.extend(Fence::outside(span));
                let drafts = executed_span_drafts(
                    &image,
                    &backing,
                    &ran,
                    &roots,
                    &fences,
                    &mut self.trimmed_in_boot_overwrites,
                )?;
                for mut draft in drafts {
                    trim_in_boot_leading_non_code_prefix(
                        &mut draft,
                        &ran,
                        &backing,
                        &mut self.trimmed_in_boot_overwrites,
                    );
                    let physical = draft.geometry.physical;
                    let words = ran.range(physical.start..physical.end);
                    let words = words.map(|(&pa, _)| pa).collect();
                    self.supersede(DraftCapturedBank::into_bank(draft), words)?;
                }
            }
        }
        for pa in changed {
            self.history
                .changed(pa, &self.settled[word(pa)], number, self.latest_run);
            roots.forget_word(pa);
        }
        for &pa in written {
            self.settled[word(pa)].copy_from_slice(&rdram[word(pa)]);
            self.history.written(pa, number);
        }
        self.history.prune(executed_by_pa);
        Ok(())
    }

    fn generation_of(&self, bank: &BootCaptureBankV1) -> u32 {
        self.superseded
            .iter()
            .map(|earlier| &earlier.bank)
            .filter(|earlier| overlaps(earlier, bank))
            .map(|earlier| earlier.generation + 1)
            .max()
            .unwrap_or(0)
    }

    fn supersede(
        &mut self,
        mut bank: BootCaptureBankV1,
        ran: BTreeSet<u32>,
    ) -> Result<(), BootCaptureError> {
        // A slot that alternates between two loads is two banks, not one per load.
        if let Some(kept) = self
            .superseded
            .iter_mut()
            .find(|kept| same_image(&kept.bank, &bank))
        {
            merge_roots(&mut kept.bank.seed_roots, &bank.seed_roots);
            kept.ran.extend(ran);
            return Ok(());
        }
        bank.generation = self.generation_of(&bank);
        bank.bank = captured_bank_name(bank.va_start, bank.generation);
        if self.superseded.len() == MAX_TOTAL_GENERATIONS {
            return Err(BootCaptureError::GenerationCapExceeded {
                cap: GenerationCap::Total,
                physical_address: bank.physical_start,
            });
        }
        self.superseded.push(Superseded { bank, ran });
        check_generation_caps(self.superseded.iter().map(|kept| &kept.bank))
    }

    /// Join the banks live at the end of the run to the superseded ones. Also
    /// returns how many superseded banks are not live any more and the exact
    /// per-bank executed virtual addresses (keeping superseded and live
    /// generations isolated from each other).
    pub(super) fn finish(
        self,
        live: Vec<BootCaptureBankV1>,
        live_executed_by_pa: &BTreeMap<u32, ExecutedObservation>,
    ) -> Result<
        (
            Vec<BootCaptureBankV1>,
            usize,
            BTreeMap<String, BTreeSet<u32>>,
        ),
        BootCaptureError,
    > {
        let mut banks: Vec<BootCaptureBankV1> = self
            .superseded
            .iter()
            .map(|kept| kept.bank.clone())
            .collect();
        let mut executed_vas_by_bank: BTreeMap<String, BTreeSet<u32>> = self
            .superseded
            .iter()
            .map(|kept| {
                let vas = kept
                    .ran
                    .iter()
                    .map(|&pa| kept.bank.va_start + (pa - kept.bank.physical_start))
                    .collect();
                (kept.bank.bank.clone(), vas)
            })
            .collect();
        let mut gone = banks.len();
        for mut bank in live {
            let bank_len = bank.va_end - bank.va_start;
            let phys_end = bank.physical_start + bank_len;
            let live_vas = live_executed_by_pa
                .range(bank.physical_start..phys_end)
                .filter_map(|(&pa, obs)| {
                    let expected_va = bank.va_start + (pa - bank.physical_start);
                    (obs.virtual_pc == expected_va).then_some(expected_va)
                });
            if let Some(kept) = banks[..self.superseded.len()]
                .iter_mut()
                .find(|kept| same_image(kept, &bank))
            {
                merge_roots(&mut kept.seed_roots, &bank.seed_roots);
                executed_vas_by_bank
                    .entry(kept.bank.clone())
                    .or_default()
                    .extend(live_vas);
                gone -= 1;
                continue;
            }
            bank.generation = self.generation_of(&bank);
            bank.bank = captured_bank_name(bank.va_start, bank.generation);
            executed_vas_by_bank
                .entry(bank.bank.clone())
                .or_default()
                .extend(live_vas);
            banks.push(bank);
        }
        check_generation_caps(&banks)?;
        banks.sort_by(|left, right| left.bank.cmp(&right.bank));
        Ok((banks, gone, executed_vas_by_bank))
    }
}

#[cfg(test)]
mod tests {
    use super::super::TranslationSnapshot;
    use super::*;
    use fn64_cpu_runtime::RecompContext;

    fn bank(physical_start: u32, fill: u8) -> BootCaptureBankV1 {
        BootCaptureBankV1 {
            bank: String::new(),
            va_start: 0x8000_0000 | physical_start,
            va_end: (0x8000_0000 | physical_start) + 8,
            physical_start,
            bytes_sha256: String::new(),
            bytes: vec![fill; 8],
            seed_roots: vec![0x8000_0000 | physical_start],
            generation: 0,
        }
    }

    #[test]
    fn superseded_banks_stop_at_the_total_cap() {
        let mut ledger = GenerationLedger::new(&[]);
        for slot in 0..MAX_TOTAL_GENERATIONS as u32 {
            ledger
                .supersede(bank(0x0010_0000 + slot * 0x1000, 1), BTreeSet::new())
                .unwrap();
        }
        // A repeat of a kept image takes no room.
        ledger
            .supersede(bank(0x0010_0000, 1), BTreeSet::new())
            .unwrap();
        assert_eq!(
            ledger.supersede(bank(0x0020_0000, 1), BTreeSet::new()),
            Err(BootCaptureError::GenerationCapExceeded {
                cap: GenerationCap::Total,
                physical_address: 0x0020_0000,
            })
        );
    }

    #[test]
    fn pruned_history_still_rewinds_to_every_live_run() {
        let executed = |last_run| ExecutedObservation {
            virtual_pc: 0x8020_0000,
            translation: TranslationSnapshot::capture(&RecompContext::new()),
            last_run,
        };
        let mut history = WordHistory::new();
        history.written(0, 1);
        // The word holds 1 from boundary 1, 2 from 4 and 3 from 8; code runs
        // at boundaries 2, 6 and 9.
        history.changed(0, &[0; 4], 1, 0);
        history.changed(0, &[1; 4], 4, 2);
        history.changed(0, &[2; 4], 8, 6);
        assert_eq!(history.past_len, 2);
        let seen = |history: &WordHistory, run| {
            let mut image = [3; 4];
            history.rewind(&mut image, run);
            image
        };
        assert_eq!([seen(&history, 2), seen(&history, 6)], [[1; 4], [2; 4]]);
        assert_eq!(seen(&history, 9), [3; 4]);

        history.prune_at = 0;
        history.prune(&BTreeMap::from([(0x100, executed(2)), (0x104, executed(9))]));
        assert_eq!(history.past_len, 1);
        assert_eq!(seen(&history, 2), [1; 4]);
    }

    #[test]
    fn a_root_is_forgotten_with_its_word() {
        let mut roots = ObservedRoots::default();
        roots.insert(0x8020_0000, 0x0020_0000);
        roots.insert(0x0010_0000, 0x0020_0000);
        roots.insert(0x8020_0004, 0x0020_0004);
        roots.forget_word(0x0020_0000);
        assert_eq!(roots.addresses(), &BTreeSet::from([0x8020_0004]));
    }
}
