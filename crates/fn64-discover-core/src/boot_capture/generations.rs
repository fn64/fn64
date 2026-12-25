//! Generational boot capture: executed code a later load or unpack replaces is
//! kept as the bank it was, under bounded caps.

use super::{
    executed_span_drafts, BootBackingView, BootCaptureBankV1, BootCaptureError,
    DraftCapturedBank, ExecutedObservation, PhysicalSpan, VirtualSpan, WordBitmap,
    LOW_MEM_EXCEPTION_PAGE_END,
};
use fn64_cpu_runtime::Rdram;
use std::collections::{BTreeMap, BTreeSet};

/// Generations that may hold one 4 KiB physical page.
pub const MAX_GENERATIONS_PER_PAGE: usize = 8;
/// Superseded banks, and banks past generation zero, one capture may hold.
pub const MAX_TOTAL_GENERATIONS: usize = 32;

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

pub(super) fn check_generation_caps(banks: &[BootCaptureBankV1]) -> Result<(), BootCaptureError> {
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

/// The banks executed code was in before a write replaced it.
pub(super) struct GenerationLedger {
    /// RDRAM as of the last instruction boundary, in storage layout, so it
    /// still holds what executed code held when a write replaces it.
    settled: Vec<u8>,
    settled_written: WordBitmap,
    superseded: Vec<BootCaptureBankV1>,
}

impl GenerationLedger {
    pub(super) fn new(rdram: &[u8]) -> Self {
        Self {
            settled: rdram.to_vec(),
            settled_written: WordBitmap::new(),
            superseded: Vec::new(),
        }
    }

    pub(super) fn has_superseded(&self) -> bool {
        !self.superseded.is_empty()
    }

    /// Fold in one instruction boundary's RDRAM writes. If they change executed
    /// code, first keep the whole span that code was in and forget that the
    /// span ran, so the rest of the same load is not a further generation.
    pub(super) fn settle(
        &mut self,
        written: &[u32],
        rdram: &[u8],
        (boot_va, boot_phys): (VirtualSpan, PhysicalSpan),
        executed_by_pa: &mut BTreeMap<u32, ExecutedObservation>,
        roots: &mut ObservedRoots,
    ) -> Result<(), BootCaptureError> {
        debug_assert!(written.iter().all(|&pa| pa >= LOW_MEM_EXCEPTION_PAGE_END));
        let word = |pa: u32| pa as usize..pa as usize + 4;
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
            let drafts = {
                let backing = BootBackingView {
                    boot_va,
                    boot_phys,
                    guest_written: &self.settled_written,
                };
                let image = Rdram::new(&mut self.settled);
                executed_span_drafts(&image, &backing, executed_by_pa, roots.addresses())?
            };
            for draft in drafts {
                let span = draft.geometry.physical;
                if replaced.range(span.start..span.end).next().is_none() {
                    continue;
                }
                let ran: Vec<u32> = executed_by_pa
                    .range(span.start..span.end)
                    .map(|(&pa, _)| pa)
                    .collect();
                for pa in ran {
                    executed_by_pa.remove(&pa);
                }
                self.supersede(DraftCapturedBank::into_bank(draft))?;
            }
        }
        for pa in changed {
            roots.forget_word(pa);
        }
        for &pa in written {
            self.settled[word(pa)].copy_from_slice(&rdram[word(pa)]);
            self.settled_written.set((pa >> 2) as usize);
        }
        Ok(())
    }

    fn generation_of(&self, bank: &BootCaptureBankV1) -> u32 {
        self.superseded
            .iter()
            .filter(|earlier| overlaps(earlier, bank))
            .map(|earlier| earlier.generation + 1)
            .max()
            .unwrap_or(0)
    }

    fn supersede(&mut self, mut bank: BootCaptureBankV1) -> Result<(), BootCaptureError> {
        // A slot that alternates between two loads is two banks, not one per load.
        if let Some(kept) = self.superseded.iter_mut().find(|kept| same_image(kept, &bank)) {
            merge_roots(&mut kept.seed_roots, &bank.seed_roots);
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
        self.superseded.push(bank);
        check_generation_caps(&self.superseded)
    }

    /// Join the banks live at the end of the run to the superseded ones. Also
    /// returns how many superseded banks are not live any more.
    pub(super) fn finish(
        self,
        live: Vec<BootCaptureBankV1>,
    ) -> Result<(Vec<BootCaptureBankV1>, usize), BootCaptureError> {
        let mut banks = self.superseded.clone();
        let mut gone = banks.len();
        for mut bank in live {
            if let Some(kept) = banks[..self.superseded.len()]
                .iter_mut()
                .find(|kept| same_image(kept, &bank))
            {
                merge_roots(&mut kept.seed_roots, &bank.seed_roots);
                gone -= 1;
                continue;
            }
            bank.generation = self.generation_of(&bank);
            bank.bank = captured_bank_name(bank.va_start, bank.generation);
            banks.push(bank);
        }
        check_generation_caps(&banks)?;
        banks.sort_by(|left, right| left.bank.cmp(&right.bank));
        Ok((banks, gone))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            ledger.supersede(bank(0x0010_0000 + slot * 0x1000, 1)).unwrap();
        }
        // A repeat of a kept image takes no room.
        ledger.supersede(bank(0x0010_0000, 1)).unwrap();
        assert_eq!(
            ledger.supersede(bank(0x0020_0000, 1)),
            Err(BootCaptureError::GenerationCapExceeded {
                cap: GenerationCap::Total,
                physical_address: 0x0020_0000,
            })
        );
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
