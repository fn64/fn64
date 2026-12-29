//! Builds a small ROM whose unknown IPL3 would load an ELF executable.

const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
pub const ELF_AT: usize = 0x1900;
pub const ENTRY: u32 = 0x8000_0408;

pub struct Segment {
    pub kind: u32,
    pub flags: u32,
    pub file_at: u32,
    pub vaddr: u32,
    pub paddr: u32,
    pub bytes: Vec<u8>,
    pub mem_len: u32,
}

impl Segment {
    fn new(flags: u32, file_at: u32, vaddr: u32, words: &[u32]) -> Self {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
        let mem_len = bytes.len() as u32;
        Self {
            kind: PT_LOAD,
            flags,
            file_at,
            vaddr,
            paddr: 0,
            bytes,
            mem_len,
        }
    }
}

/// A ROM with an unknown IPL3 and one ELF at `ELF_AT`.
pub fn elf_rom(wide: bool, entry: u32, segments: &[Segment]) -> Vec<u8> {
    let mut rom = vec![0; 0x4000];
    rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    rom[0x3e] = b'P';
    let elf = &mut rom[ELF_AT..];
    let mut put = |at: usize, bytes: &[u8]| elf[at..at + bytes.len()].copy_from_slice(bytes);
    let sign_extended = |address: u32| i64::from(address as i32).to_be_bytes();
    put(0, &[0x7f, b'E', b'L', b'F', 1 + u8::from(wide), 2]);
    put(0x10, &[0, 2, 0, 8]);
    let count = (segments.len() as u16).to_be_bytes();
    let (table, stride) = if wide { (0x40, 0x38) } else { (0x34, 0x20) };
    if wide {
        put(0x18, &sign_extended(entry));
        put(0x20, &(table as u64).to_be_bytes());
        put(0x36, &(stride as u16).to_be_bytes());
        put(0x38, &count);
    } else {
        put(0x18, &entry.to_be_bytes());
        put(0x1c, &(table as u32).to_be_bytes());
        put(0x2a, &(stride as u16).to_be_bytes());
        put(0x2c, &count);
    }
    for (index, segment) in segments.iter().enumerate() {
        let at = table + index * stride;
        let file_len = segment.bytes.len() as u32;
        put(at, &segment.kind.to_be_bytes());
        if wide {
            put(at + 0x04, &segment.flags.to_be_bytes());
            put(at + 0x08, &u64::from(segment.file_at).to_be_bytes());
            put(at + 0x10, &sign_extended(segment.vaddr));
            put(at + 0x18, &sign_extended(segment.paddr));
            put(at + 0x20, &u64::from(file_len).to_be_bytes());
            put(at + 0x28, &u64::from(segment.mem_len).to_be_bytes());
        } else {
            put(at + 0x04, &segment.file_at.to_be_bytes());
            put(at + 0x08, &segment.vaddr.to_be_bytes());
            put(at + 0x0c, &segment.paddr.to_be_bytes());
            put(at + 0x10, &file_len.to_be_bytes());
            put(at + 0x14, &segment.mem_len.to_be_bytes());
            put(at + 0x18, &segment.flags.to_be_bytes());
        }
        if (segment.file_at as usize) < 0x1000 {
            put(segment.file_at as usize, &segment.bytes);
        }
    }
    rom
}

/// Text whose entry is its third word, and a data segment.
pub fn segments() -> Vec<Segment> {
    vec![
        Segment::new(
            PF_X | 4,
            0x400,
            0x8000_0400,
            &[
                0xdead_beef,
                0xdead_beef,
                0x3c08_8000, // lui   $t0, 0x8000
                0x8d09_1000, // lw    $t1, 0x1000($t0)
                0x3c0a_a400, // lui   $t2, 0xa400
                0x8d4b_000c, // lw    $t3, 12($t2)
                0xad09_2000, // sw    $t1, 0x2000($t0)
                0xad0b_2004, // sw    $t3, 0x2004($t0)
                0xad1d_2008, // sw    $sp, 0x2008($t0)
                0x1000_ffff, // b     .
                0,
            ],
        ),
        Segment::new(6, 0x500, 0x8000_1000, &[0x1234_5678, 0]),
    ]
}
