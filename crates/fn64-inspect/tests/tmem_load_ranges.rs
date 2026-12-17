use fn64_inspect::{dump_tmem_textures, DlMode, InspectError, RdramLayout, TmemTextureEntry};
use sha2::{Digest, Sha256};

const BASE: usize = 0x40;
const SNAPSHOT_LEN: usize = 192;
const COMMAND_BYTES: usize = 24;

#[derive(Clone, Copy, Debug)]
enum Load {
    Block,
    Tile,
    Tlut,
}

impl Load {
    fn words(self, s: u32, t: u32) -> (u32, u32) {
        match self {
            Load::Block => (0xf300_0000 | s << 12 | t, (s + 1) << 12),
            // Fractional quarters exercise truncation at both corners.
            Load::Tile => (
                0xf400_0000 | (4 * s + 3) << 12 | (4 * t + 1),
                (4 * (s + 1) + 2) << 12 | (4 * (t + 1) + 3),
            ),
            Load::Tlut => (0xf000_0000 | s << 14 | t << 2, (s + 2) << 14 | t << 2),
        }
    }

    // Independent byte oracle for the reference renderer's source_texel,
    // load_tile_into_tmem, load_block_into_tmem and load_tlut_span.
    // Enumerate each source texel, coalescing shared 4-bit bytes within each row.
    fn source_rows(self, width: usize, size: u32, s: usize, t: usize) -> Vec<Vec<usize>> {
        if matches!(self, Load::Tlut) {
            let start = 2 * (t * width + s);
            return vec![(start..start + 6).collect()];
        }
        let rows = if matches!(self, Load::Tile) { 2 } else { 1 };
        (t..t + rows)
            .map(|y| {
                let mut bytes = Vec::new();
                for x in s..=s + 1 {
                    let texel = y * width + x;
                    match size {
                        0 => bytes.push(texel / 2),
                        1 => bytes.push(texel),
                        2 => bytes.extend(2 * texel..2 * texel + 2),
                        3 => bytes.extend(4 * texel..4 * texel + 4),
                        _ => unreachable!(),
                    }
                }
                bytes.dedup();
                bytes
            })
            .collect()
    }
}

fn dump_entries(
    logical: &[u8],
    words: (u32, u32),
    image: u32,
    base: usize,
    mode: DlMode,
    layout: RdramLayout,
) -> Result<Vec<TmemTextureEntry>, InspectError> {
    let mut snapshot = logical.to_vec();
    // Choose a different tile size so using the tile to address the image is observable.
    let tile_size = 3 - ((image >> 19) & 3);
    let commands = [
        (image, base as u32),
        (0xf500_0300 | tile_size << 19, 0),
        words,
    ];
    for (dst, (w0, w1)) in snapshot.as_chunks_mut::<8>().0.iter_mut().zip(commands) {
        let w0 = match mode {
            DlMode::RawRdp => w0 & 0x3fff_ffff,
            DlMode::F3dex2 => w0,
        };
        dst[..4].copy_from_slice(&w0.to_be_bytes());
        dst[4..].copy_from_slice(&w1.to_be_bytes());
    }
    if layout == RdramLayout::WordNative {
        for word in snapshot.as_chunks_mut::<4>().0 {
            word.reverse();
        }
    }
    let report = dump_tmem_textures(&snapshot, 0, Some(COMMAND_BYTES as u32), mode, layout)?;
    assert_eq!(report.texture_count, report.textures.len());
    Ok(report.textures)
}

fn dump(
    logical: &[u8],
    words: (u32, u32),
    image: u32,
    base: usize,
    mode: DlMode,
    layout: RdramLayout,
) -> Result<TmemTextureEntry, InspectError> {
    let mut entries = dump_entries(logical, words, image, base, mode, layout)?;
    assert_eq!(entries.len(), 1);
    Ok(entries.pop().unwrap())
}

#[test]
fn load_ranges_match_per_texel_byte_oracle() {
    for load in [Load::Block, Load::Tile, Load::Tlut] {
        for (s, t) in [(1, 1), (0, 0), (1, 0), (0, 1)] {
            for width in [8, 5] {
                for size in [2, 0, 1, 3] {
                    for mode in [DlMode::F3dex2, DlMode::RawRdp] {
                        for layout in [RdramLayout::BigEndian, RdramLayout::WordNative] {
                            check_load_range(load, s, t, width, size, mode, layout);
                        }
                    }
                }
            }
        }
    }
}

fn check_load_range(
    load: Load,
    s: usize,
    t: usize,
    width: usize,
    size: u32,
    mode: DlMode,
    layout: RdramLayout,
) {
    let rows = load.source_rows(width, size, s, t);
    let offsets: Vec<usize> = rows.iter().flatten().copied().collect();
    let context = format!("{load:?} ({s},{t}) width={width} size={size} {mode:?} {layout:?}");
    let inspect = |logical: &[u8], base| {
        dump(
            logical,
            load.words(s as u32, t as u32),
            0xfd00_0000 | size << 19 | (width as u32 - 1),
            base,
            mode,
            layout,
        )
    };
    let mut logical: Vec<u8> = (0..SNAPSHOT_LEN as u8).collect();
    let selected: Vec<_> = offsets.iter().map(|&i| logical[BASE + i]).collect();
    let digest = format!("{:x}", Sha256::digest(&selected));
    let entry = inspect(&logical, BASE).unwrap();
    assert_eq!(entry.sha256_hex, digest, "{context} source={selected:02x?}");
    assert_eq!(entry.byte_len, offsets.len(), "{context}");
    let expected_width = if matches!(load, Load::Tlut) { 3 } else { 2 };
    assert_eq!(entry.width, expected_width, "{context}");
    assert_eq!(entry.height as usize, rows.len(), "{context}");

    for &offset in &offsets {
        logical[BASE + offset] ^= 0xff;
        assert_ne!(
            inspect(&logical, BASE).unwrap().sha256_hex,
            digest,
            "{context} inside +{offset}"
        );
        logical[BASE + offset] ^= 0xff;
    }
    for (address, byte) in logical.iter_mut().enumerate().skip(COMMAND_BYTES) {
        if !offsets.iter().any(|offset| BASE + offset == address) {
            *byte ^= 0xff;
        }
    }
    assert_eq!(
        inspect(&logical, BASE).unwrap().sha256_hex,
        digest,
        "{context} outside"
    );

    let last_row = rows.last().unwrap();
    let at_end = SNAPSHOT_LEN - last_row.last().unwrap() - 1;
    assert!(inspect(&logical, at_end).is_ok(), "{context} exact fit");
    let past_end = at_end + 1;
    let error = inspect(&logical, past_end).unwrap_err();
    let InspectError::OutOfBounds {
        addr,
        len,
        rdram_len,
    } = error
    else {
        panic!("{context} expected an address error, got {error}");
    };
    assert_eq!(addr as usize, past_end + last_row[0], "{context}");
    assert_eq!(len, last_row.len(), "{context}");
    assert_eq!(rdram_len, SNAPSHOT_LEN, "{context}");
}

#[test]
fn tmem_no_op_spans_skip_even_an_unresolved_source() {
    for mode in [DlMode::F3dex2, DlMode::RawRdp] {
        for layout in [RdramLayout::BigEndian, RdramLayout::WordNative] {
            for words in [
                (0xf300_2001, 1 << 12),     // zero count
                (0xf300_0000, 4095 << 12),  // exactly 4096 wraps to zero
                (0xf300_0000, 2048 << 12),  // over 2048
                (0xf300_0000 | 2048 << 12, 0), // inverted to 2049
                (0xf400_0000 | 7 << 12, 3 << 12), // integer S width zero
                (0xf400_0004, 3),           // reversed integer T
            ] {
                for base in [BASE, 0x0080_0000] {
                    let entries = dump_entries(&[0; SNAPSHOT_LEN], words, 0xfd10_0007, base, mode, layout)
                        .unwrap();
                    assert!(entries.is_empty(), "{words:x?} {mode:?} {layout:?}");
                }
            }
        }
    }
}

#[test]
fn tmem_no_op_spans_require_no_image_and_do_not_consume_indices() {
    for mode in [DlMode::F3dex2, DlMode::RawRdp] {
        let mut mem = [0u8; 48];
        let mask = if mode == DlMode::RawRdp { 0x3fff_ffff } else { u32::MAX };
        let commands = [
            (0xf400_0004u32, 0u32), // reversed T before any image
            (0xfd88_0007, 40),
            (0xf300_0000, 0),
            (0xf300_0000, 2048 << 12),
            (0xf300_1000, 1 << 12),
        ];
        for (pair, (w0, w1)) in mem.chunks_exact_mut(8).zip(commands) {
            pair[..4].copy_from_slice(&(w0 & mask).to_be_bytes());
            pair[4..].copy_from_slice(&w1.to_be_bytes());
        }
        mem[40..42].copy_from_slice(&[1, 2]);
        let report = dump_tmem_textures(&mem, 0, Some(40), mode, RdramLayout::BigEndian).unwrap();
        assert_eq!(report.texture_count, 2);
        for (i, entry) in report.textures.iter().enumerate() {
            assert_eq!(entry.load_index, i);
            assert_eq!(entry.sha256_hex, format!("{:x}", Sha256::digest([i as u8 + 1])));
        }
    }
}

#[test]
fn tmem_wrapped_spans_hash_only_the_selected_texels_in_row_order() {
    let logical: Vec<u8> = (0..BASE + 8192)
        .map(|i| (i ^ (i >> 8)) as u8)
        .collect();
    // I8, width 1024. Wrapped rows can overlap. Each contributes in full.
    for (words, start, width, rows) in [
        ((0xf400_0000 | 4095 << 12 | 7, 3 << 12 | 11), 2047, 3074, 2),
        ((0xf300_0000 | 4093 << 12 | 1, 0), 5117, 4, 1),
        ((0xf300_0000 | 2049 << 12, 0), 2049, 2048, 1),
        ((0xf300_0000, 2047 << 12), 0, 2048, 1),
    ] {
        let mut digest = Sha256::new();
        for row in 0..rows {
            let s = BASE + start + row * 1024;
            digest.update(&logical[s..s + width]);
        }
        let expected = format!("{:x}", digest.finalize());
        for mode in [DlMode::F3dex2, DlMode::RawRdp] {
            for layout in [RdramLayout::BigEndian, RdramLayout::WordNative] {
                let entry = dump(&logical, words, 0xfd88_03ff, BASE, mode, layout).unwrap();
                assert_eq!((entry.width, entry.height), (width as u32, rows as u32));
                assert_eq!(entry.byte_len, width * rows);
                assert_eq!(entry.sha256_hex, expected);
                let short = logical.len() - (start + (rows - 1) * 1024 + width) + 1;
                assert!(matches!(
                    dump(&logical, words, 0xfd88_03ff, short, mode, layout),
                    Err(InspectError::OutOfBounds { .. })
                ));
            }
        }
    }
}

#[test]
fn palette_entry_count_boundary() {
    let mut logical = [0x55; BASE + 2048];
    logical[BASE + 12..BASE + 16].copy_from_slice(&[1, 2, 3, 4]);
    for mode in [DlMode::F3dex2, DlMode::RawRdp] {
        for layout in [RdramLayout::BigEndian, RdramLayout::WordNative] {
            let inspect = |w1| dump(&logical, (0xf000_0000, w1), 0xfd10_0007, BASE, mode, layout);
            let shifted = dump(
                &logical, (0xf000_0000 | 2 << 14 | 4, 3 << 14 | 4), 0xfd10_0003, BASE, mode, layout,
            ).unwrap();
            assert_eq!(shifted.byte_len, 4);
            assert_eq!(shifted.sha256_hex, format!("{:x}", Sha256::digest([1, 2, 3, 4])));
            assert!(matches!(
                dump(&logical, (0xf000_0000 | 5 << 14, 4 << 14), 0xfd10_0000, BASE, mode, layout),
                Err(InspectError::InvalidArgument(msg)) if msg.contains("inverted source span")
            ));
            for count in [256, 257, 513, 1024] {
                let entry = inspect((count - 1) << 14).unwrap();
                let selected = &logical[BASE..BASE + 2 * count as usize];
                assert_eq!(entry.byte_len, selected.len());
                assert_eq!(entry.sha256_hex, format!("{:x}", Sha256::digest(selected)));
            }
            assert!(matches!(
                dump(&logical, (0xf000_0000, 1023 << 14), 0xfd10_0000, BASE + 1, mode, layout),
                Err(InspectError::OutOfBounds { len: 2048, .. })
            ));
        }
    }
}
