//! How PI DMA blocks use the shared transfer buffer in each direction.
//!
//! The PI fetches at most 128 bytes at a time into a buffer, whole halfwords
//! from the cartridge bus, and writes each block to RDRAM. The first block
//! handles a misaligned destination, and gets it partly wrong: it fetches the
//! whole block but drops the last `misalignment` bytes of it, so RDRAM keeps a
//! hole. Every later block starts on eight bytes.
//!
//! Sources: n64brew, "Parallel Interface", "Internal process" and "Internal
//! process: first block"; ISC ares `n64/pi/dma.cpp` (`PI::dmaWrite`), which
//! adds the shorter second block after a first one cut to fewer than eight
//! bytes by the end of an RDRAM page; MIT n64-systemtest
//! `src/tests/cart_memory/dma.rs`, which checks both on hardware.

use crate::rom::{DmaMemory, DmaWriterChannel};

const BUFFER: u32 = 128;
const RDRAM_PAGE: u32 = 0x800;
pub type PiBuffer = [u8; BUFFER as usize];

/// Address latches from which a length-only PI DMA continues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PiAddresses {
    pub cart: u32,
    pub dram: u32,
}

impl PiAddresses {
    fn after(cart: u32, transferred: u32, dram_end: u32) -> Self {
        Self {
            cart: (cart & !1).wrapping_add(transferred),
            dram: dram_end & 0x00ff_fffe,
        }
    }
}

/// PI_RD_LEN counts aligned RDRAM words from the block length alone.
/// A misaligned source can therefore send bytes left by an earlier DMA.
/// Hardware measurements: MIT nemu64-test 6bc158b7, cart_memory/dma.rs.
pub struct PiRead {
    dram: u32,
    len: u32,
}

impl PiRead {
    pub fn new(dram: u32, len: u32) -> Self {
        Self { dram: dram & !1, len }
    }

    pub fn sent(&self) -> u32 {
        self.len.next_multiple_of(2)
    }

    pub fn addresses(&self, cart: u32) -> PiAddresses {
        PiAddresses::after(cart, self.sent(), self.dram_end())
    }

    pub fn dram_end(&self) -> u32 {
        // Full buffers preserve the starting skew. A page cut clears it.
        if self.len > RDRAM_PAGE - self.dram % RDRAM_PAGE {
            (self.dram + self.len).next_multiple_of(8)
        } else {
            (self.dram & !7) + self.len.next_multiple_of(8)
        }
    }

    pub fn read<M: DmaMemory + ?Sized>(&self, rdram: &M, buffer: &mut PiBuffer) -> Vec<u8> {
        let base = self.dram & !7;
        let words = rdram.dma_read_bytes_flat(base as usize, (self.dram_end() - base) as usize);
        let mut sent = Vec::with_capacity(self.sent() as usize);
        let mut dram = self.dram;
        let end = dram + self.len;
        while dram < end {
            let len = (end - dram).min(BUFFER).min(RDRAM_PAGE - dram % RDRAM_PAGE);
            let offset = ((dram & !7) - base) as usize;
            let fetched = len.next_multiple_of(8) as usize;
            buffer[..fetched].copy_from_slice(&words[offset..offset + fetched]);
            let start = (dram & 7) as usize;
            let count = len.next_multiple_of(2) as usize;
            let first = count.min(buffer.len() - start);
            sent.extend_from_slice(&buffer[start..start + first]);
            sent.extend_from_slice(&buffer[..count - first]);
            dram += len;
        }
        sent
    }
}

/// A contiguous copy out of the fetched bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PiRun {
    pub dram: u32,
    pub fetched: u32,
    pub len: u32,
}

/// The effect of one device-to-RDRAM transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PiBlocks {
    runs: Vec<PiRun>,
    fetched: u32,
    dram_end: u32,
    /// Bytes fetched by the end of each block up to the first that ends on
    /// eight bytes with a full buffer behind it. The rest follow a fixed rule.
    head_ends: Vec<u32>,
}

impl PiBlocks {
    /// `dram` is a `PI_DRAM_ADDR` value and `len` the bytes asked for, one
    /// more than the length register holds. The register has no bit 0.
    pub fn new(dram: u32, len: u32) -> Self {
        let dram = dram & !1;
        let mut plan = Self {
            runs: Vec::with_capacity(3),
            fetched: 0,
            dram_end: dram,
            head_ends: Vec::with_capacity(2),
        };
        let mut buffer = BUFFER;
        let mut first = true;
        while plan.fetched < len {
            let left = len - plan.fetched;
            let dram = plan.dram_end;
            let misaligned = dram & 7;
            if !first && buffer == BUFFER {
                // Aligned from here on: the remaining blocks touch.
                let rest = left.next_multiple_of(2);
                plan.push(rest, rest);
                break;
            }
            let page_left = RDRAM_PAGE - (dram & (RDRAM_PAGE - 1));
            let block = left.min(buffer - misaligned).min(page_left);
            let halfwords = block.next_multiple_of(2);
            let bytewise = first && block < BUFFER - 1 - misaligned;
            let kept = if bytewise { block } else { halfwords };
            plan.push(halfwords, kept.saturating_sub(misaligned));
            plan.head_ends.push(plan.fetched);
            buffer = if page_left < 8 {
                BUFFER - misaligned
            } else {
                BUFFER
            };
            first = false;
        }
        plan
    }

    fn push(&mut self, fetched: u32, written: u32) {
        let run = PiRun {
            dram: self.dram_end,
            fetched: self.fetched,
            len: written,
        };
        self.fetched += fetched;
        self.dram_end = (run.dram + written).next_multiple_of(8);
        match self.runs.last_mut() {
            Some(last)
                if last.dram + last.len == run.dram && last.fetched + last.len == run.fetched =>
            {
                last.len += written;
            }
            _ if written == 0 => {}
            _ => self.runs.push(run),
        }
    }

    /// Copy `fetched`, the bytes the device put on the bus, to RDRAM.
    pub fn write<M: DmaMemory + ?Sized>(&self, rdram: &mut M, fetched: &[u8]) {
        self.write_from(rdram, 0, fetched);
    }

    /// Each landed block replaces just the bytes it fetched. A shorter
    /// following block leaves the rest available to a later PI_RD_LEN.
    pub fn retain(&self, buffer: &mut PiBuffer, start: u32, fetched: &[u8]) {
        assert!(fetched.len() <= (self.fetched - start) as usize);
        let mut offset = 0;
        while offset < fetched.len() {
            let end = (self.block_end(start + offset as u32) - start) as usize;
            buffer[..end - offset].copy_from_slice(&fetched[offset..end]);
            offset = end;
        }
    }

    /// Bytes fetched by the end of the block that starts after `fetched` bytes,
    /// which must be zero or the end of another block.
    pub fn block_end(&self, fetched: u32) -> u32 {
        if let Some(&end) = self.head_ends.iter().find(|&&end| end > fetched) {
            return end;
        }
        // Behind the head every byte fetched is written, so the last of them
        // is at `dram_end` less its padding to eight bytes.
        let last = self.runs.last().map_or(self.dram_end, |run| run.dram + run.len);
        let dram = last - (self.fetched - fetched);
        let page_left = RDRAM_PAGE - (dram & (RDRAM_PAGE - 1));
        self.fetched.min(fetched + BUFFER.min(page_left))
    }

    /// Copy the part of the transfer that was fetched from `start` on.
    pub fn write_from<M: DmaMemory + ?Sized>(&self, rdram: &mut M, start: u32, fetched: &[u8]) {
        let end = start + fetched.len() as u32;
        for run in &self.runs {
            let (from, to) = (run.fetched.max(start), (run.fetched + run.len).min(end));
            if from < to {
                let bytes = &fetched[(from - start) as usize..(to - start) as usize];
                let dram = run.dram + (from - run.fetched);
                rdram.dma_write_bytes(DmaWriterChannel::Pi, dram as usize, bytes);
            }
        }
    }

    pub fn runs(&self) -> &[PiRun] {
        &self.runs
    }

    /// Bytes read from the device, and how far `PI_CART_ADDR` moves.
    pub const fn fetched(&self) -> u32 {
        self.fetched
    }

    pub fn addresses(&self, cart: u32) -> PiAddresses {
        PiAddresses::after(cart, self.fetched, self.dram_end)
    }

    /// `PI_DRAM_ADDR` after the transfer.
    pub const fn dram_end(&self) -> u32 {
        self.dram_end
    }

    /// One past the last RDRAM byte written, or `None` if nothing is.
    pub fn written_end(&self) -> Option<u32> {
        self.runs.last().map(|run| run.dram + run.len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLE: u8 = 0xaa;

    /// What RDRAM holds from `dram` on after a transfer of a counting pattern.
    fn written(plan: &PiBlocks, dram: u32, size: usize) -> Vec<u8> {
        let mut bytes = vec![HOLE; size];
        for run in plan.runs() {
            for i in 0..run.len {
                bytes[(run.dram - dram + i) as usize] = (run.fetched + i) as u8;
            }
        }
        bytes
    }

    fn check(dram: u32, len: u32, expected: &[u8]) {
        let plan = PiBlocks::new(dram, len);
        assert_eq!(
            written(&plan, dram, expected.len()),
            expected,
            "{dram:#x}, {len} bytes"
        );
        assert_eq!(plan.fetched(), len.next_multiple_of(2), "{dram:#x}, {len}");
        assert_eq!(
            plan.dram_end(),
            (dram + expected.len() as u32).next_multiple_of(8),
            "{dram:#x}, {len} bytes"
        );
    }

    /// n64-systemtest `PIDMAMisaligned` and `PIDMAMisalignedCrossPage`: a
    /// first block of `room` bytes, and the aligned blocks after it. An odd
    /// last byte grows to a halfword after the first block, or at the end of
    /// the buffer; the end of a page does not count (n64brew, ares).
    fn one_hole(misaligned: u32, room: u32, len: u32) -> Vec<u8> {
        let grows = len > room || (room == 128 - misaligned && len == room - 1);
        let fetched = if grows { len.next_multiple_of(2) } else { len };
        let size = if fetched < room {
            fetched.saturating_sub(misaligned)
        } else {
            fetched
        };
        (0..size)
            .map(|x| {
                if (room - misaligned..room).contains(&x) {
                    HOLE
                } else {
                    x as u8
                }
            })
            .collect()
    }

    #[test]
    fn an_aligned_transfer_is_one_run() {
        for (len, bytes) in [
            (1, 1),
            (2, 2),
            (7, 7),
            (124, 124),
            (125, 125),
            (126, 126),
            (127, 128),
            (128, 128),
            (129, 130),
            (133, 134),
            (0x1001, 0x1002),
        ] {
            let plan = PiBlocks::new(0x10, len);
            assert_eq!(
                plan.runs(),
                [PiRun {
                    dram: 0x10,
                    fetched: 0,
                    len: bytes
                }]
            );
            assert_eq!(plan.fetched(), len.next_multiple_of(2));
            assert_eq!(plan.dram_end(), (0x10 + bytes).next_multiple_of(8));
        }
        // The page ends the first block, so its odd byte is no longer the last.
        for (dram, len, bytes) in [
            (0x7e0, 31, 31),
            (0x7e0, 33, 34),
            (0x7f8, 7, 7),
            (0x7f8, 9, 10),
        ] {
            assert_eq!(PiBlocks::new(dram, len).written_end(), Some(dram + bytes));
        }
    }

    #[test]
    fn a_misaligned_first_block_leaves_a_hole() {
        for misaligned in [2, 4, 6] {
            for len in 1..300 {
                check(
                    0x10 + misaligned,
                    len,
                    &one_hole(misaligned, 128 - misaligned, len),
                );
                check(
                    0x7c0 + misaligned,
                    len,
                    &one_hole(misaligned, 64 - misaligned, len),
                );
            }
        }
    }

    /// n64-systemtest `PIDMAMisalignedEndOfPage`.
    #[test]
    fn a_first_block_under_eight_bytes_shortens_the_second() {
        for misaligned in [2u32, 4, 6] {
            let page_left = 8 - misaligned;
            for len in 1..300 {
                let fetched = if len >= page_left {
                    len.next_multiple_of(2)
                } else {
                    len
                };
                let mut size = if fetched < page_left {
                    fetched.saturating_sub(misaligned)
                } else {
                    fetched
                };
                let first_hole = page_left.saturating_sub(misaligned);
                let second_hole = page_left + 128 - misaligned;
                if size > second_hole {
                    size += misaligned;
                }
                let expected: Vec<u8> = (0..size)
                    .map(|x| match x {
                        x if (first_hole..page_left).contains(&x) => HOLE,
                        x if (second_hole..second_hole + misaligned).contains(&x) => HOLE,
                        x if x >= second_hole => (x - misaligned) as u8,
                        x => x as u8,
                    })
                    .collect();
                check(0x800 - page_left, len, &expected);
            }
        }
    }

    /// The block rule, step by step, against the runs that skip over it.
    #[test]
    fn blocks_end_at_the_buffer_and_at_the_rdram_page() {
        for (dram, len, ends) in [
            (0x5c0, 400, &[128, 256, 384, 400][..]),
            (0x5c0, 127, &[128]),
            (0x5c6, 300, &[122, 250, 300]),
            // The first block after a page end is short by the misalignment.
            (0x7fe, 300, &[2, 124, 252, 300]),
            // A later block ends with the page too.
            (0x740, 300, &[128, 192, 300]),
        ] {
            let plan = PiBlocks::new(dram, len);
            let mut seen = Vec::new();
            while seen.last() != Some(&plan.fetched()) {
                seen.push(plan.block_end(seen.last().copied().unwrap_or(0)));
            }
            assert_eq!(seen, ends, "{len} bytes to {dram:#x}");
        }
    }
}
