use super::elf_rom::{segments, Segment, ENTRY};

pub const COMPRESSED_ENTRY: u32 = ENTRY + 64;

/// Synthetic raw LZ4 blocks. The entry follows a 64-byte run, beyond the
/// compressed file extent. The data block repeats a word and has a BSS tail.
pub fn compressed_segments() -> Vec<Segment> {
    let mut loads = segments();
    for segment in &mut loads {
        segment.flags |= 0x1000;
        segment.paddr = segment.vaddr;
        segment.vaddr += 0x80;
    }
    let mut text = vec![0x1f, 0xaa, 1, 0, 44, 0xf0, 29];
    text.extend_from_slice(&loads[0].bytes);
    loads[0].bytes = text;
    loads[0].mem_len += 64;
    loads[1].bytes = vec![0x4c, 0x12, 0x34, 0x56, 0x78, 4, 0, 0x50, 1, 2, 3, 4, 5];
    loads[1].mem_len = 0x100;
    loads.insert(
        0,
        Segment {
            kind: 0x64e3_6341,
            flags: 5,
            file_at: 0x200,
            vaddr: 0,
            paddr: 0,
            bytes: vec![0; 8],
            mem_len: 0,
        },
    );
    loads
}
