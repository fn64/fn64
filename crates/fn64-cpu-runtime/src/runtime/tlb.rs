//! The TLB of one CPU context.

use super::TlbEntryRaw;
use std::ops::Deref;

pub const TLB_ENTRIES: usize = 32;

/// The 32 raw entries. Reading them goes through [`Deref`]. There is no
/// `DerefMut`, so every change goes through [`Tlb::write`] or [`Tlb::replace`].
#[derive(Clone, Debug, Default)]
pub struct Tlb {
    entries: [TlbEntryRaw; TLB_ENTRIES],
}

impl Tlb {
    /// Change one entry.
    pub fn write(&mut self, index: usize, entry: TlbEntryRaw) {
        self.entries[index] = entry;
    }

    /// Take over the entries of another thread, a snapshot or a capture.
    pub fn replace(&mut self, entries: [TlbEntryRaw; TLB_ENTRIES]) {
        self.entries = entries;
    }
}

impl From<[TlbEntryRaw; TLB_ENTRIES]> for Tlb {
    fn from(entries: [TlbEntryRaw; TLB_ENTRIES]) -> Self {
        Self { entries }
    }
}

impl Deref for Tlb {
    type Target = [TlbEntryRaw; TLB_ENTRIES];

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}
