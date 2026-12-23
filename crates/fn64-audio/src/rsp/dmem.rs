//! RSP DMEM (data memory) — the 0x1000-byte scratchpad the audio ucode reads
//! voice/envelope/ADPCM data out of and writes finished PCM into, plus the
//! `RSP_MEM_*` byte-lane-swizzled accessors the RSPRecomp-generated C emits.
//!
//! ## Why the byte-lane XOR (and why it matches fn64-runtime's `MEM_*`)
//!
//! The RSPRecomp codegen emits sub-word memory accesses as `RSP_MEM_B(off,
//! base)`, `RSP_MEM_H_LOAD(off, base)`, `RSP_MEM_W_LOAD(off, base)` etc.
//! Per the MIT-licensed RSPRecomp-generated C ABI and fn64-runtime's RDRAM
//! contract, word storage is host-native-endian, so a big-endian guest
//! byte/halfword address must be XOR-corrected onto the right lane within the
//! little-endian-stored word — exactly the `^2` (halfword) / `^3` (byte)
//! trick fn64-runtime's `rdram.rs` already documents and uses for main-RDRAM
//! `MEM_*`. We replicate the SAME lane math here for the 0x1000-byte DMEM so
//! the generated audio-ucode entry points observe identical bytes.
//!
//! Aligned words use native-endian backing with no whole-address XOR;
//! halfwords and bytes occupy their `^2`/`^3` lanes. RSP scalar accesses have
//! no alignment exception, however, so multi-byte operations walk consecutive
//! architectural bytes rather than treating an unaligned host pointer as a
//! native integer. The RSP address space wraps at 0x1000 (`rsp_mem_mask =
//! 0x1FFF` in the codegen masks IMEM+DMEM; DMEM proper is the low 0x1000), so
//! every addressed byte is masked into range before the lane XOR.

/// RSP DMEM size: 4 KiB. The RSP has 4 KiB DMEM + 4 KiB IMEM; only DMEM holds
/// the data the compute ops touch (IMEM is instructions, handled by the
/// recompiler at generation time, not at run time).
pub const DMEM_SIZE: usize = 0x1000;

/// The DMEM address mask. RSP data addresses wrap within the 4 KiB DMEM.
pub const DMEM_MASK: u32 = 0x0FFF;

/// `RSP_TRACE_DMEM_WRITES`, parsed at the first write that may trace.
static WATCH: std::sync::OnceLock<Option<std::ops::Range<usize>>> = std::sync::OnceLock::new();

/// Whether the environment is known to request no write tracing, so a store
/// need not be reported byte by byte.
#[inline]
fn write_tracing_ruled_out() -> bool {
    matches!(WATCH.get(), Some(None))
}

#[inline]
fn trace_write(kind: &str, address: u32, width: usize, value: u32) {
    if !write_tracing_ruled_out() {
        trace_watched_write(kind, address, width, value);
    }
}

#[cold]
#[inline(never)]
fn trace_watched_write(kind: &str, address: u32, width: usize, value: u32) {
    if crate::rsp::recomp::content_safe_diagnostics() {
        return;
    }
    let Some(watch) = WATCH
        .get_or_init(|| {
            crate::diag_env::diag_env("RSP_TRACE_DMEM_WRITES").map(|spec| {
                let (offset, count) = spec.split_once(':').unwrap_or_else(|| {
                    panic!("RSP_TRACE_DMEM_WRITES must be OFFSET:COUNT, got {spec:?}")
                });
                let offset = usize::from_str_radix(offset.trim_start_matches("0x"), 16)
                    .unwrap_or_else(|_| panic!("RSP_TRACE_DMEM_WRITES offset must be hexadecimal"));
                let count = count.parse::<usize>().unwrap_or_else(|_| {
                    panic!("RSP_TRACE_DMEM_WRITES count must be decimal bytes")
                });
                let end = offset
                    .checked_add(count)
                    .expect("RSP_TRACE_DMEM_WRITES range overflow");
                assert!(
                    offset < end && end <= DMEM_SIZE,
                    "RSP_TRACE_DMEM_WRITES range must be nonempty and within DMEM"
                );
                offset..end
            })
        })
        .as_ref()
    else {
        return;
    };
    let overlaps =
        (0..width).any(|byte| watch.contains(&((address as usize + byte) & DMEM_MASK as usize)));
    if overlaps {
        eprintln!(
            "[fn64-rsp-dmem-write] kind={kind} addr={:#05x} width={width} value={value:#010x}",
            address & DMEM_MASK
        );
    }
}

/// The 4 KiB RSP data memory scratchpad, with native-endian-word storage and
/// the `^2`/`^3` byte-lane-swizzled sub-word accessors the generated ucode C
/// links against. Fixed-size (never grows), unlike main RDRAM.
#[derive(Clone)]
pub struct Dmem {
    bytes: Box<[u8; DMEM_SIZE]>,
}

impl Default for Dmem {
    fn default() -> Self {
        Dmem::new()
    }
}

impl Dmem {
    /// A zeroed DMEM.
    pub fn new() -> Self {
        Dmem {
            bytes: Box::new([0u8; DMEM_SIZE]),
        }
    }

    /// Raw view of the whole 4 KiB, for bulk DMA fill/drain (the ucode's DMA
    /// engine loads voice data in and stores PCM out through here). No
    /// swizzle — this is the flat backing store; sub-word structure is
    /// imposed only by the `RSP_MEM_*` accessors.
    pub fn as_bytes(&self) -> &[u8; DMEM_SIZE] {
        &self.bytes
    }

    /// Mutable raw view of the whole 4 KiB, for bulk DMA fill.
    pub fn as_bytes_mut(&mut self) -> &mut [u8; DMEM_SIZE] {
        &mut self.bytes
    }

    /// Load the halfwords at even `offset`, `offset + 2`, ... into `lanes`.
    /// An aligned big-endian halfword is one little-endian pair in its `^2`
    /// lane, so no byte needs its own swizzle.
    #[inline]
    pub(crate) fn read_aligned_halves(&self, offset: u32, lanes: &mut [i16]) {
        debug_assert_eq!(offset & 1, 0);
        for (i, lane) in lanes.iter_mut().enumerate() {
            let o = ((offset.wrapping_add(2 * i as u32) ^ 2) & DMEM_MASK) as usize;
            *lane = i16::from_le_bytes([self.bytes[o], self.bytes[o | 1]]);
        }
    }

    /// The aligned 16-byte row at `offset` as eight lanes.
    #[inline]
    pub(crate) fn read_row(&self, offset: u32) -> [i16; 8] {
        let start = (offset & DMEM_MASK & !0xF) as usize;
        let row: [u8; 16] = self.bytes[start..start + 16].try_into().expect("16-byte row");
        std::array::from_fn(|i| i16::from_le_bytes([row[(2 * i) ^ 2], row[(2 * i) ^ 3]]))
    }

    /// Inverse of [`Self::read_aligned_halves`]. Returns `false`, storing
    /// nothing, while write tracing may want the bytes one at a time.
    #[inline]
    #[must_use]
    pub(crate) fn write_aligned_halves(
        &mut self,
        offset: u32,
        lanes: impl Iterator<Item = i16>,
    ) -> bool {
        debug_assert_eq!(offset & 1, 0);
        if !write_tracing_ruled_out() {
            return false;
        }
        for (i, lane) in lanes.enumerate() {
            let o = ((offset.wrapping_add(2 * i as u32) ^ 2) & DMEM_MASK) as usize;
            [self.bytes[o], self.bytes[o | 1]] = lane.to_le_bytes();
        }
        true
    }

    /// Inverse of [`Self::read_row`], refusing like
    /// [`Self::write_aligned_halves`].
    #[inline]
    #[must_use]
    pub(crate) fn write_row(&mut self, offset: u32, lanes: &[i16; 8]) -> bool {
        if !write_tracing_ruled_out() {
            return false;
        }
        let start = (offset & DMEM_MASK & !0xF) as usize;
        let row: [u8; 16] = std::array::from_fn(|i| lanes[(i ^ 2) / 2].to_le_bytes()[i & 1]);
        self.bytes[start..start + 16].copy_from_slice(&row);
        true
    }

    /// `RSP_MEM_W_LOAD`: four consecutive architectural big-endian bytes.
    /// The public SGI RSP guide specifies no LW alignment exception and uses
    /// all twelve effective-address bits, so an unaligned word must not be
    /// reinterpreted as four consecutive bytes of native-word backing.
    #[inline]
    pub fn read_w(&self, offset: u32) -> i32 {
        if offset & 3 == 0 {
            let start = (offset & DMEM_MASK) as usize;
            let word = self.bytes[start..start + 4].try_into().expect("4-byte word");
            return i32::from_le_bytes(word);
        }
        i32::from_be_bytes(core::array::from_fn(|byte| {
            self.read_bu(offset.wrapping_add(byte as u32))
        }))
    }

    /// `RSP_MEM_W_STORE`: four consecutive architectural big-endian bytes.
    #[inline]
    pub fn write_w(&mut self, offset: u32, value: i32) {
        if offset & 3 == 0 {
            let start = (offset & DMEM_MASK) as usize;
            self.bytes[start..start + 4].copy_from_slice(&value.to_le_bytes());
        } else {
            for (byte, value) in value.to_be_bytes().into_iter().enumerate() {
                let address = offset.wrapping_add(byte as u32);
                self.bytes[((address ^ 3) & DMEM_MASK) as usize] = value;
            }
        }
        trace_write("word", offset, 4, value as u32);
    }

    /// `RSP_MEM_H_LOAD`: two consecutive architectural big-endian bytes.
    pub fn read_h(&self, offset: u32) -> i16 {
        i16::from_be_bytes([self.read_bu(offset), self.read_bu(offset.wrapping_add(1))])
    }

    /// `RSP_MEM_H_STORE`: two consecutive architectural big-endian bytes.
    pub fn write_h(&mut self, offset: u32, value: i16) {
        for (byte, value) in value.to_be_bytes().into_iter().enumerate() {
            let address = offset.wrapping_add(byte as u32);
            self.bytes[((address ^ 3) & DMEM_MASK) as usize] = value;
        }
        trace_write("half", offset, 2, value as u16 as u32);
    }

    /// `RSP_MEM_HU_LOAD`: unsigned two-byte architectural load.
    pub fn read_hu(&self, offset: u32) -> u16 {
        u16::from_be_bytes([self.read_bu(offset), self.read_bu(offset.wrapping_add(1))])
    }

    /// `RSP_MEM_B`: int8_t, byte-lane XOR `offset ^ 3`, sign-extended.
    pub fn read_b(&self, offset: u32) -> i8 {
        let o = ((offset ^ 3) & DMEM_MASK) as usize;
        self.bytes[o] as i8
    }

    /// `RSP_MEM_B` store: byte-lane XOR `offset ^ 3`.
    pub fn write_b(&mut self, offset: u32, value: i8) {
        let o = ((offset ^ 3) & DMEM_MASK) as usize;
        self.bytes[o] = value as u8;
        trace_write("byte", offset, 1, value as u8 as u32);
    }

    /// `RSP_MEM_BU`: uint8_t, byte-lane XOR `offset ^ 3`, zero-extended.
    pub fn read_bu(&self, offset: u32) -> u8 {
        let o = ((offset ^ 3) & DMEM_MASK) as usize;
        self.bytes[o]
    }

    /// `RSP_MEM_BU` store: byte-lane XOR `offset ^ 3`.
    pub fn write_bu(&mut self, offset: u32, value: u8) {
        let o = ((offset ^ 3) & DMEM_MASK) as usize;
        self.bytes[o] = value;
        trace_write("byte", offset, 1, value as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmem_is_4kib_and_zeroed() {
        let d = Dmem::new();
        assert_eq!(d.as_bytes().len(), DMEM_SIZE);
        assert!(d.as_bytes().iter().all(|&b| b == 0));
    }

    #[test]
    fn word_roundtrips_native_no_swizzle() {
        let mut d = Dmem::new();
        d.write_w(0x40, 0x1234_5678);
        assert_eq!(d.read_w(0x40), 0x1234_5678);
    }

    #[test]
    fn byte_lane_swizzle_matches_word_layout() {
        // Store a word, then read its individual bytes via the ^3-swizzled
        // byte accessor: byte k of the big-endian value must come back at
        // word_off+k, exactly as fn64-runtime's rdram MEM_* contract.
        let mut d = Dmem::new();
        // A native-word store of 0xAABBCCDD lays bytes [DD CC BB AA] in memory
        // (little-endian host). MEM_BU(word+0) with ^3 reads lane 0^3=3 = 0xAA.
        d.write_w(0x00, 0xAABB_CCDDu32 as i32);
        assert_eq!(d.read_bu(0x00), 0xAA); // most-significant byte first
        assert_eq!(d.read_bu(0x01), 0xBB);
        assert_eq!(d.read_bu(0x02), 0xCC);
        assert_eq!(d.read_bu(0x03), 0xDD);
    }

    #[test]
    fn halfword_swizzle_matches_word_layout() {
        let mut d = Dmem::new();
        d.write_w(0x10, 0x1122_3344);
        // MEM_HU(word+0) ^2 -> high halfword 0x1122; +2 -> low 0x3344.
        assert_eq!(d.read_hu(0x10), 0x1122);
        assert_eq!(d.read_hu(0x12), 0x3344);
    }

    #[test]
    fn unaligned_scalar_words_and_halves_follow_logical_byte_addresses() {
        let mut d = Dmem::new();
        d.write_w(0x101, 0x1122_3344);
        assert_eq!(d.read_w(0x101), 0x1122_3344);
        assert_eq!(
            (0..4)
                .map(|byte| d.read_bu(0x101 + byte))
                .collect::<Vec<_>>(),
            [0x11, 0x22, 0x33, 0x44]
        );

        d.write_h(0x107, 0x5566);
        assert_eq!(d.read_hu(0x107), 0x5566);
        assert_eq!(d.read_bu(0x107), 0x55);
        assert_eq!(d.read_bu(0x108), 0x66);
    }

    #[test]
    fn unaligned_scalar_access_wraps_each_byte_within_dmem() {
        let mut d = Dmem::new();
        d.write_w(0x0ffe, 0x89ab_cdefu32 as i32);
        assert_eq!(d.read_w(0x0ffe) as u32, 0x89ab_cdef);
        assert_eq!(d.read_bu(0x0ffe), 0x89);
        assert_eq!(d.read_bu(0x0fff), 0xab);
        assert_eq!(d.read_bu(0x0000), 0xcd);
        assert_eq!(d.read_bu(0x0001), 0xef);
    }

    #[test]
    fn signed_byte_and_halfword_sign_extend() {
        let mut d = Dmem::new();
        d.write_b(0x20, -1);
        assert_eq!(d.read_b(0x20), -1);
        assert_eq!(d.read_bu(0x20), 0xFF);
        d.write_h(0x24, -2);
        assert_eq!(d.read_h(0x24), -2);
        assert_eq!(d.read_hu(0x24), 0xFFFE);
    }

    #[test]
    fn address_wraps_within_4kib() {
        let mut d = Dmem::new();
        // 0x1000 wraps to 0x000; verify the mask is applied, not a panic.
        d.write_bu(0x1000, 0x5A);
        assert_eq!(d.read_bu(0x0000), 0x5A);
    }
}
