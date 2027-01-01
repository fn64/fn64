use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::{write::ZlibEncoder, Compression};

use super::*;
use crate::shader_manifest::presentation_triangle_fragment_wgsl;
use crate::state::{ImageFormat, PixelSize, TextureLutMode};
use crate::tmem::{
    TileBindingParams, TmemGpuProjection, TLUT_MODE_DISABLED, TLUT_MODE_IA16, TLUT_MODE_RGBA16,
    TMEM_VALIDITY_WORDS,
};

pub(super) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(super) fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "fn64-texture-pack-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

static NEXT_TEMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn empty_tmem() -> TmemGpuProjection {
    TmemGpuProjection {
        bytes: [0u8; 4096],
        validity_words: [0u32; TMEM_VALIDITY_WORDS],
    }
}

fn write_tmem_byte(tmem: &mut TmemGpuProjection, addr: usize, val: u8) {
    let addr = addr & 0x0FFF;
    tmem.bytes[addr] = val;
    tmem.validity_words[addr / 32] |= 1u32 << (addr % 32);
}

fn write_tmem_row_bytes(
    tmem: &mut TmemGpuProjection,
    base_word: u32,
    line_words: u32,
    row: u32,
    row_bytes: &[u8],
    low_half_only: bool,
) {
    let row_base = base_word as usize * 8 + row as usize * line_words as usize * 8;
    let mask = if low_half_only { 0x07FF } else { 0x0FFF };
    for (i, &b) in row_bytes.iter().enumerate() {
        let linear = row_base + i;
        let phys = if (row & 1) != 0 { linear ^ 4 } else { linear } & mask;
        write_tmem_byte(tmem, phys, b);
    }
}

fn write_tmem_tlut_entry(tmem: &mut TmemGpuProjection, index: u8, entry: u16) {
    let base = 0x0800 + usize::from(index) * 8;
    let [hi, lo] = entry.to_be_bytes();
    for lane in 0..4 {
        write_tmem_byte(tmem, base + lane * 2, hi);
        write_tmem_byte(tmem, base + lane * 2 + 1, lo);
    }
}

pub(super) fn make_tile_binding(
    tmem_word_address: u32,
    line_words: u32,
    width: u32,
    height: u32,
    format: u32,
    pixel_size: u32,
    palette: u32,
    lut_mode: u32,
) -> TileBindingParams {
    TileBindingParams {
        tmem_word_address,
        line_words,
        mask_s: 0,
        shift_s: 0,
        mode_s_mirror: 0,
        mode_s_clamp: 1,
        mask_t: 0,
        shift_t: 0,
        mode_t_mirror: 0,
        mode_t_clamp: 1,
        low_s: 0,
        low_t: 0,
        high_s: (width - 1) << 2,
        high_t: (height - 1) << 2,
        bound: 1,
        format,
        pixel_size,
        palette,
        lut_mode,
        reserved_zero: 0,
    }
}

fn png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut h = crc32fast::Hasher::new();
    h.update(tag);
    h.update(data);
    out.extend_from_slice(&h.finalize().to_be_bytes());
}

fn make_raw_png(
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    interlace: u8,
    plte: Option<&[u8]>,
    trns: Option<&[u8]>,
    raw_scanlines: &[u8],
) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = bit_depth;
    ihdr[9] = color_type;
    ihdr[12] = interlace;
    png_chunk(&mut out, b"IHDR", &ihdr);
    if let Some(p) = plte {
        png_chunk(&mut out, b"PLTE", p);
    }
    if let Some(t) = trns {
        png_chunk(&mut out, b"tRNS", t);
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw_scanlines).unwrap();
    let idat = enc.finish().unwrap();
    png_chunk(&mut out, b"IDAT", &idat);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

#[test]
fn rom_sha256_and_directory_layout_reject_path_traversal_and_resolve_canonical_paths() {
    let valid = "a".repeat(64);
    let sha = RomSha256::try_new(&valid).expect("valid 64-hex sha");
    assert_eq!(sha.as_str(), valid);

    for bad in [
        "",
        "../etc/passwd",
        &"A".repeat(64),
        &"g".repeat(64),
        &"a".repeat(63),
        &format!("{}/x", "a".repeat(62)),
    ] {
        assert!(
            RomSha256::try_new(bad).is_err(),
            "expected invalid ROM SHA-256 to be rejected: {bad:?}"
        );
    }

    let root = textures_root_dir(Some(Path::new("/data")));
    assert_eq!(root, Path::new("/data/fn64/textures"));
    assert_eq!(
        rom_textures_dir(&root, &sha),
        Path::new("/data/fn64/textures").join(&valid)
    );
    assert_eq!(
        rom_texture_dumps_dir(&root, &sha),
        Path::new("/data/fn64/textures").join(&valid).join("dumps")
    );
    assert_eq!(textures_root_dir(None), Path::new(".fn64/textures"));
}

#[test]
fn tmem_and_rdram_decoders_produce_identical_hashes_across_direct_and_tlut_formats() {
    // 1. RGBA16 4x4 (2 words/row -> exercises odd-row XOR4 exchange).
    let mut rgba16_rdram = Vec::new();
    let mut tmem = empty_tmem();
    for row in 0..4u32 {
        let mut row_bytes = Vec::new();
        for col in 0..4u32 {
            let r5 = (col * 8 + row) & 0x1F;
            let g5 = (row * 7 + 3) & 0x1F;
            let b5 = ((col + row) * 4) & 0x1F;
            let a1 = (col + row) & 1;
            let word = ((r5 << 11) | (g5 << 6) | (b5 << 1) | a1) as u16;
            row_bytes.extend_from_slice(&word.to_be_bytes());
        }
        rgba16_rdram.extend_from_slice(&row_bytes);
        write_tmem_row_bytes(&mut tmem, 0, 1, row, &row_bytes, false);
    }
    let tile_at_0 = make_tile_binding(0, 1, 4, 4, 0, 2, 0, TLUT_MODE_DISABLED);
    let (from_tmem, geom) = decode_tmem_tile(&tmem, tile_at_0).expect("decode RGBA16 from TMEM");
    assert_eq!((geom.width, geom.height), (4, 4));
    let from_rdram = decode_rdram_texture(
        &rgba16_rdram,
        ImageFormat::Rgba,
        PixelSize::Bits16,
        4,
        4,
        8,
        None,
        0,
    )
    .expect("decode RGBA16 from RDRAM");
    assert_eq!(from_tmem, from_rdram);
    assert_eq!(from_tmem.hash(), from_rdram.hash());

    // Moving the same texture to a different TMEM word address must keep the hash identical.
    let mut tmem_shifted = empty_tmem();
    for row in 0..4u32 {
        write_tmem_row_bytes(
            &mut tmem_shifted,
            16,
            1,
            row,
            &rgba16_rdram[row as usize * 8..(row as usize + 1) * 8],
            false,
        );
    }
    let tile_at_16 = make_tile_binding(16, 1, 4, 4, 0, 2, 0, TLUT_MODE_DISABLED);
    let (from_shifted, _) = decode_tmem_tile(&tmem_shifted, tile_at_16).expect("shifted TMEM");
    assert_eq!(from_shifted.hash(), from_tmem.hash());

    // 2. CI4 8x2 with RGBA16 TLUT (palette swap must produce distinct hash).
    let mut ci4_tmem = empty_tmem();
    let ci4_rdram: [u8; 8] = [0x01, 0x23, 0x45, 0x67, 0x76, 0x54, 0x32, 0x10];
    write_tmem_row_bytes(&mut ci4_tmem, 0, 1, 0, &ci4_rdram[0..4], true);
    write_tmem_row_bytes(&mut ci4_tmem, 0, 1, 1, &ci4_rdram[4..8], true);
    let mut tlut = [0u16; 256];
    for i in 0..16u8 {
        let entry = ((u16::from(i) * 2) << 11) | ((u16::from(15 - i) * 2) << 6) | 1;
        let idx = (2u8 << 4) | i; // palette 2
        tlut[usize::from(idx)] = entry;
        write_tmem_tlut_entry(&mut ci4_tmem, idx, entry);
    }
    let ci4_tile = make_tile_binding(0, 1, 8, 2, 2, 0, 2, TLUT_MODE_RGBA16);
    let (ci4_from_tmem, _) = decode_tmem_tile(&ci4_tmem, ci4_tile).expect("CI4 TMEM decode");
    let ci4_from_rdram = decode_rdram_texture(
        &ci4_rdram,
        ImageFormat::ColorIndex,
        PixelSize::Bits4,
        8,
        2,
        4,
        Some((TextureLutMode::Rgba16, &tlut)),
        2,
    )
    .expect("CI4 RDRAM decode");
    assert_eq!(ci4_from_tmem, ci4_from_rdram);
    assert_eq!(ci4_from_tmem.hash(), ci4_from_rdram.hash());

    // Palette swap changes one entry -> hash must change.
    let mut swapped_tmem = ci4_tmem;
    write_tmem_tlut_entry(&mut swapped_tmem, (2u8 << 4) | 3, 0x003F);
    let (ci4_swapped, _) = decode_tmem_tile(&swapped_tmem, ci4_tile).expect("swapped CI4 decode");
    assert_ne!(ci4_swapped.hash(), ci4_from_tmem.hash());

    // 3. CI8 with IA16 TLUT.
    let mut ci8_tmem = empty_tmem();
    let ci8_rdram: [u8; 8] = [0, 1, 2, 3, 3, 2, 1, 0];
    write_tmem_row_bytes(&mut ci8_tmem, 0, 1, 0, &ci8_rdram[0..4], true);
    write_tmem_row_bytes(&mut ci8_tmem, 0, 1, 1, &ci8_rdram[4..8], true);
    let mut ia_tlut = [0u16; 256];
    for (idx, val) in [(0u8, 0xFF80u16), (1, 0x80FF), (2, 0x40C0), (3, 0x0000)] {
        ia_tlut[usize::from(idx)] = val;
        write_tmem_tlut_entry(&mut ci8_tmem, idx, val);
    }
    let ci8_tile = make_tile_binding(0, 1, 4, 2, 2, 1, 0, TLUT_MODE_IA16);
    let (ci8_from_tmem, _) = decode_tmem_tile(&ci8_tmem, ci8_tile).expect("CI8 IA16 decode");
    let ci8_from_rdram = decode_rdram_texture(
        &ci8_rdram,
        ImageFormat::ColorIndex,
        PixelSize::Bits8,
        4,
        2,
        4,
        Some((TextureLutMode::Ia16, &ia_tlut)),
        0,
    )
    .expect("CI8 IA16 RDRAM decode");
    assert_eq!(ci8_from_tmem, ci8_from_rdram);

    // 4. RGBA32 2x2 split low/high 2 KiB banks.
    let mut rgba32_tmem = empty_tmem();
    let rgba32_rdram: [u8; 16] = [
        0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xA0, 0xB0, 0xC0, 0xD0, 0xE0, 0xF0,
        0xFF,
    ];
    for row in 0..2u32 {
        for col in 0..2u32 {
            let src = (row as usize * 2 + col as usize) * 4;
            let linear = row as usize * 8 + col as usize * 2;
            let rg0 = if (row & 1) != 0 { linear ^ 4 } else { linear } & 0x07FF;
            let rg1 = if (row & 1) != 0 {
                (linear + 1) ^ 4
            } else {
                linear + 1
            } & 0x07FF;
            write_tmem_byte(&mut rgba32_tmem, rg0, rgba32_rdram[src]);
            write_tmem_byte(&mut rgba32_tmem, rg1, rgba32_rdram[src + 1]);
            write_tmem_byte(&mut rgba32_tmem, 0x0800 | rg0, rgba32_rdram[src + 2]);
            write_tmem_byte(&mut rgba32_tmem, 0x0800 | rg1, rgba32_rdram[src + 3]);
        }
    }
    let rgba32_tile = make_tile_binding(0, 1, 2, 2, 0, 3, 0, TLUT_MODE_DISABLED);
    let (r32_tmem, _) = decode_tmem_tile(&rgba32_tmem, rgba32_tile).expect("RGBA32 TMEM");
    let r32_rdram = decode_rdram_texture(
        &rgba32_rdram,
        ImageFormat::Rgba,
        PixelSize::Bits32,
        2,
        2,
        8,
        None,
        0,
    )
    .expect("RGBA32 RDRAM");
    assert_eq!(r32_tmem, r32_rdram);

    // 5. Invalid/unwritten TMEM byte must fail loudly (never invent zero bytes).
    let mut bad_tmem = tmem;
    bad_tmem.validity_words[0] &= !(1u32 << 2);
    let err = decode_tmem_tile(&bad_tmem, tile_at_0).expect_err("unwritten byte must fail");
    assert!(matches!(
        err,
        TexturePackError::InvalidTmemByte { address: 2 }
    ));

    // 6. RGBA32 base address >= 256 (0x0800) wraps modulo 256 words into each
    // 2 KiB half, matching `tmem::PreparedTexelReader` and `SplitBankSlot::project`.
    let wrapped_rgba32_tile = make_tile_binding(256, 1, 2, 2, 0, 3, 0, TLUT_MODE_DISABLED);
    let (wrapped_tmem, _) =
        decode_tmem_tile(&rgba32_tmem, wrapped_rgba32_tile).expect("RGBA32 base 256 wraps to 0");
    assert_eq!(wrapped_tmem, r32_tmem);
}

#[test]
fn png_codec_round_trips_rgba8_and_decodes_all_filter_types_rgb_gray_palette_and_trns() {
    // RGBA8 encode -> decode round-trip.
    let pixels: Vec<u8> = (0..(6 * 5 * 4))
        .map(|i| ((i * 37 + 11) % 256) as u8)
        .collect();
    let encoded = encode_rgba8_png(6, 5, &pixels).expect("encode PNG");
    let decoded = decode_png(&encoded).expect("decode PNG");
    assert_eq!((decoded.width(), decoded.height()), (6, 5));
    assert_eq!(decoded.rgba8(), pixels.as_slice());

    // Test all 5 scanline filters (None, Sub, Up, Average, Paeth) on a 3x5 RGBA image.
    let expected_rows: [[u8; 12]; 5] = [
        [10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255],
        [15, 25, 35, 255, 45, 55, 65, 255, 75, 85, 95, 255],
        [20, 30, 40, 200, 50, 60, 70, 180, 80, 90, 100, 160],
        [25, 35, 45, 128, 60, 70, 80, 64, 95, 105, 115, 32],
        [30, 40, 50, 255, 10, 90, 20, 255, 200, 150, 100, 255],
    ];
    let mut filtered = Vec::new();
    for y in 0..5usize {
        let filter = y as u8;
        filtered.push(filter);
        let cur = &expected_rows[y];
        let prev = if y == 0 {
            &[0u8; 12]
        } else {
            &expected_rows[y - 1]
        };
        for i in 0..12usize {
            let left = if i >= 4 { cur[i - 4] } else { 0 };
            let up = prev[i];
            let up_left = if i >= 4 { prev[i - 4] } else { 0 };
            let fbyte = match filter {
                0 => cur[i],
                1 => cur[i].wrapping_sub(left),
                2 => cur[i].wrapping_sub(up),
                3 => cur[i].wrapping_sub(((u16::from(left) + u16::from(up)) >> 1) as u8),
                4 => {
                    let p = i32::from(left) + i32::from(up) - i32::from(up_left);
                    let pa = (p - i32::from(left)).abs();
                    let pb = (p - i32::from(up)).abs();
                    let pc = (p - i32::from(up_left)).abs();
                    let pred = if pa <= pb && pa <= pc {
                        left
                    } else if pb <= pc {
                        up
                    } else {
                        up_left
                    };
                    cur[i].wrapping_sub(pred)
                }
                _ => unreachable!(),
            };
            filtered.push(fbyte);
        }
    }
    let filtered_png = make_raw_png(3, 5, 8, 6, 0, None, None, &filtered);
    let decoded_filtered = decode_png(&filtered_png).expect("decode all 5 PNG filters");
    let flat_expected: Vec<u8> = expected_rows.iter().flatten().copied().collect();
    assert_eq!(decoded_filtered.rgba8(), flat_expected.as_slice());

    // RGB8 + tRNS color-key transparency.
    let rgb_png = make_raw_png(
        2,
        1,
        8,
        2,
        0,
        None,
        Some(&[0, 255, 0, 0, 0, 255]), // magenta key
        &[0, 255, 0, 255, 10, 20, 30],
    );
    let dec_rgb = decode_png(&rgb_png).expect("decode RGB+tRNS");
    assert_eq!(dec_rgb.rgba8(), &[255, 0, 255, 0, 10, 20, 30, 255]);

    // Indexed 4-bit PLTE + tRNS.
    let plte = [255, 0, 0, 0, 255, 0];
    let trns = [128];
    let pal_png = make_raw_png(2, 1, 4, 3, 0, Some(&plte), Some(&trns), &[0, 0x01]);
    let dec_pal = decode_png(&pal_png).expect("decode PLTE+tRNS");
    assert_eq!(dec_pal.rgba8(), &[255, 0, 0, 128, 0, 255, 0, 255]);

    // Corrupt CRC fails loudly.
    let mut bad_crc = encoded.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    assert!(matches!(
        decode_png(&bad_crc),
        Err(TexturePackError::PngCodec(_))
    ));

    // Interlaced PNG fails loudly.
    let interlaced = make_raw_png(1, 1, 8, 6, 1, None, None, &[0, 1, 2, 3, 4]);
    assert!(matches!(
        decode_png(&interlaced),
        Err(TexturePackError::PngCodec(_))
    ));
}

#[test]
fn ktx2_codec_round_trips_uncompressed_and_zlib_mip_chains_and_bgra_swizzle() {
    let mip0: Vec<u8> = (0..(4 * 4 * 4))
        .map(|i| ((i * 19 + 5) % 256) as u8)
        .collect();
    let mip1: Vec<u8> = (0..(2 * 2 * 4))
        .map(|i| ((i * 41 + 9) % 256) as u8)
        .collect();
    let mip2: Vec<u8> = vec![11, 22, 33, 255];

    for zlib in [false, true] {
        let encoded = encode_ktx2_rgba8(4, 4, &[&mip0, &mip1, &mip2], zlib).expect("encode KTX2");
        // Verify spec-compliant Khronos Basic DFD header fields (92 bytes).
        let dfd_offset = u32::from_le_bytes(encoded[48..52].try_into().unwrap()) as usize;
        let dfd_len = u32::from_le_bytes(encoded[52..56].try_into().unwrap()) as usize;
        assert_eq!(dfd_offset, 80 + 3 * 24);
        assert_eq!(dfd_len, ktx2_codec::KTX2_RGBA8_UNORM_DFD_BYTES);
        let dfd_total_size =
            u32::from_le_bytes(encoded[dfd_offset..dfd_offset + 4].try_into().unwrap()) as usize;
        assert_eq!(dfd_total_size, dfd_len);
        let decoded = decode_ktx2(&encoded).expect("decode KTX2");
        assert_eq!((decoded.width(), decoded.height()), (4, 4));
        assert_eq!(decoded.mip_level_count(), 3);
        assert_eq!(decoded.mip_levels()[0], mip0);
        assert_eq!(decoded.mip_levels()[1], mip1);
        assert_eq!(decoded.mip_levels()[2], mip2);
    }

    // BGRA8 swizzle check.
    let bgra_px = vec![10u8, 20, 30, 255];
    let mut bgra_ktx2 = encode_ktx2_rgba8(1, 1, &[&bgra_px], false).expect("encode 1x1");
    bgra_ktx2[12..16].copy_from_slice(&VK_FORMAT_B8G8R8A8_UNORM.to_le_bytes());
    let swizzled = decode_ktx2(&bgra_ktx2).expect("decode BGRA8 KTX2");
    assert_eq!(swizzled.mip_levels()[0], vec![30, 20, 10, 255]);

    // Unsupported supercompression (2 = Zstandard) fails loudly.
    let mut zstd_ktx2 = encode_ktx2_rgba8(1, 1, &[&bgra_px], false).unwrap();
    zstd_ktx2[44..48].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(
        decode_ktx2(&zstd_ktx2),
        Err(TexturePackError::Ktx2Codec(_))
    ));
}

#[test]
fn override_index_prefers_ktx2_over_png_and_async_dumper_round_trips_with_dedup() {
    let dir = TempDir::new("roundtrip");
    let rom_sha = RomSha256::try_new("b".repeat(64)).unwrap();
    let mut cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    cfg.dump_enabled = true;

    let control = TexturePackControl::new();
    // Enabling dump before configuring a dump_dir must fail loudly.
    assert!(matches!(
        control.set_dump_enabled(true),
        Err(TexturePackError::DumpDirNotConfigured)
    ));
    assert!(!control.dump_enabled());
    assert_eq!(control.configure(cfg.clone()).expect("configure empty"), 0);

    // Build two distinct textures: one decoded, one raw TMEM tile.
    let tex_a = DecodedTexture::try_new(
        2,
        2,
        vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ],
    )
    .unwrap();
    let hash_a = tex_a.hash();

    let mut tmem_b = empty_tmem();
    let blue_rgba16 = 0x003Fu16.to_be_bytes();
    let row_b = [
        blue_rgba16[0],
        blue_rgba16[1],
        blue_rgba16[0],
        blue_rgba16[1],
    ];
    write_tmem_row_bytes(&mut tmem_b, 0, 1, 0, &row_b, false);
    write_tmem_row_bytes(&mut tmem_b, 0, 1, 1, &row_b, false);
    let tile_b = make_tile_binding(0, 1, 2, 2, 0, 2, 0, TLUT_MODE_DISABLED);
    let (tex_b, _) = decode_tmem_tile(&tmem_b, tile_b).unwrap();
    let hash_b = tex_b.hash();
    assert_ne!(hash_a, hash_b);

    // Enqueue duplicates many times; dumper must deduplicate and write off-thread.
    assert_eq!(
        control.enqueue_decoded_for_dump(hash_a, tex_a.clone()),
        DumpEnqueueStatus::Queued
    );
    for _ in 0..4 {
        assert_eq!(
            control.enqueue_decoded_for_dump(hash_a, tex_a.clone()),
            DumpEnqueueStatus::AlreadySeen
        );
    }
    assert_eq!(
        control.enqueue_raw_tile_for_dump(&tmem_b, tile_b),
        DumpEnqueueStatus::Queued
    );
    for _ in 0..2 {
        assert_eq!(
            control.enqueue_raw_tile_for_dump(&tmem_b, tile_b),
            DumpEnqueueStatus::AlreadySeen
        );
    }
    // Enqueue an invalid raw tile (unwritten TMEM) and verify decode_error_count increments.
    let bad_tmem = empty_tmem();
    assert_eq!(
        control.enqueue_raw_tile_for_dump(&bad_tmem, tile_b),
        DumpEnqueueStatus::Queued
    );
    assert!(control.flush_dumps(Duration::from_secs(5)));

    let stats = control.stats();
    assert_eq!(stats.dumped_count, 2);
    assert_eq!(stats.decode_error_count, 1);
    assert_eq!(stats.error_count, 0);

    // Verify dumped PNG files exist, decode cleanly, and re-hash identically.
    let dump_a = cfg.dump_dir.join(format!("{hash_a}.png"));
    let dump_b = cfg.dump_dir.join(format!("{hash_b}.png"));
    assert!(dump_a.is_file());
    assert!(dump_b.is_file());
    let decoded_dump_a = decode_png(&fs::read(&dump_a).unwrap()).unwrap();
    assert_eq!(decoded_dump_a, tex_a);
    assert_eq!(decoded_dump_a.hash(), hash_a);
    let decoded_dump_b = decode_png(&fs::read(&dump_b).unwrap()).unwrap();
    assert_eq!(decoded_dump_b, tex_b);
    assert_eq!(decoded_dump_b.hash(), hash_b);

    // No leftover .tmp files in dump_dir.
    for entry in fs::read_dir(&cfg.dump_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.ends_with(".tmp"), "stray temp file {name}");
    }

    // Second dumper instance against the same directory skips existing files on disk.
    let second = AsyncTextureDumper::spawn(cfg.dump_dir.clone()).unwrap();
    assert_eq!(
        second.enqueue_decoded(hash_a, tex_a.clone()),
        DumpEnqueueStatus::Queued
    );
    assert!(second.flush(Duration::from_secs(5)));
    let second_stats = second.stats();
    assert_eq!(second_stats.dumped_count, 0);
    assert_eq!(second_stats.skipped_existing_count, 1);

    // Author HD overrides: PNG for hash_b, both PNG + KTX2 for hash_a (KTX2 wins).
    fs::create_dir_all(&cfg.override_dir).unwrap();
    let hd_png_a = vec![10u8; 4 * 4 * 4];
    let hd_ktx2_a = vec![200u8; 4 * 4 * 4];
    let hd_png_b = vec![77u8; 4 * 4 * 4];
    fs::write(
        cfg.override_dir.join(format!("{hash_a}.png")),
        encode_rgba8_png(4, 4, &hd_png_a).unwrap(),
    )
    .unwrap();
    fs::write(
        cfg.override_dir.join(format!("{hash_a}.ktx2")),
        encode_ktx2_rgba8(4, 4, &[&hd_ktx2_a], true).unwrap(),
    )
    .unwrap();
    fs::write(
        cfg.override_dir.join(format!("{hash_b}.png")),
        encode_rgba8_png(4, 4, &hd_png_b).unwrap(),
    )
    .unwrap();
    fs::write(cfg.override_dir.join("README.txt"), b"ignored").unwrap();

    assert_eq!(control.reload_overrides().expect("reload"), 2);
    let loaded_a = control.load_override(&hash_a).unwrap().unwrap();
    assert_eq!(loaded_a.mip_levels()[0], hd_ktx2_a);
    // PNG overrides automatically generate a full 2x2 mipmap chain (4x4 -> 2x2 -> 1x1).
    let loaded_b = control.load_override(&hash_b).unwrap().unwrap();
    assert_eq!(loaded_b.mip_levels()[0], hd_png_b);
    assert_eq!(loaded_b.mip_level_count(), 3);

    // Toggling dump_enabled bumps dump_generation without bumping overrides_generation.
    let ov_gen_before = control.overrides_generation();
    let dump_gen_before = control.dump_generation();
    control.set_dump_enabled(false).unwrap();
    assert_eq!(control.overrides_generation(), ov_gen_before);
    assert_ne!(control.dump_generation(), dump_gen_before);

    // Asynchronous override loader decodes off-thread and invokes callback.
    let callback_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cb_clone = std::sync::Arc::clone(&callback_hits);
    control.set_on_override_ready(move || {
        cb_clone.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
    assert!(matches!(
        control.poll_or_request_override(&hash_a),
        OverrideLoadStatus::Pending
    ));
    assert!(control.wait_for_pending_overrides(Duration::from_secs(5)));
    assert_eq!(callback_hits.load(std::sync::atomic::Ordering::Relaxed), 1);
    match control.poll_or_request_override(&hash_a) {
        OverrideLoadStatus::Ready(img) => assert_eq!(img.mip_levels()[0], hd_ktx2_a),
        other => panic!("expected Ready override after wait, got {other:?}"),
    }

    // Disabling overrides returns None without deleting the index.
    control.set_overrides_enabled(false);
    assert!(control.load_override(&hash_a).is_none());
    control.set_overrides_enabled(true);
    assert!(control.load_override(&hash_a).is_some());
}

#[test]
fn presentation_triangle_fragment_wgsl_passes_naga_validation() {
    let source = presentation_triangle_fragment_wgsl();
    let module = naga::front::wgsl::parse_str(&source).unwrap_or_else(|err| {
        panic!(
            "presentation_triangle_fragment_wgsl parse failed:\n{}",
            err.emit_to_string(&source)
        )
    });
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    validator
        .validate(&module)
        .expect("presentation_triangle_fragment_wgsl must pass Naga validation");
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn presentation_gpu_hd_texture_dump_and_override_round_trip() {
    use crate::state::{AlphaCompare, Color4, CoverageDestination, PrimColor};
    use crate::targets::{
        ColorTargetExtent, ColorTargetFormat, ColorTargetKey, GeometrySpanSeed, RasterVertex,
        ResolvedFragmentBlendParams, TriangleFixture, TrianglePipelineDeviceOutcome,
        TrianglePipelineRenderer, TriangleRasterParams, TriangleTargetExtent,
        UninitializedTrianglePipeline,
    };
    use crate::{CombineParams, HeadlessBackend, PresentationMsaa, PresentationSpriteFilter};

    let outcome = pollster::block_on(
        UninitializedTrianglePipeline::new(HeadlessBackend::default()).request(),
    )
    .expect("request GPU pipeline");
    let TrianglePipelineDeviceOutcome::Ready(mut pipeline) = outcome else {
        panic!("host-gpu-tests requires an available GPU adapter");
    };

    // Build a 4x4 solid native RED RGBA16 TMEM texture.
    let mut tmem = empty_tmem();
    let red_rgba16 = 0xF801u16.to_be_bytes(); // R=31, G=0, B=0, A=1 -> [255, 0, 0, 255]
    let mut red_row = Vec::new();
    for _ in 0..4 {
        red_row.extend_from_slice(&red_rgba16);
    }
    for row in 0..4u32 {
        write_tmem_row_bytes(&mut tmem, 0, 1, row, &red_row, false);
    }
    let tile_binding = make_tile_binding(0, 1, 4, 4, 0, 2, 0, TLUT_MODE_DISABLED);
    let (native_decoded, _) = decode_tmem_tile(&tmem, tile_binding).expect("decode native red");
    let native_hash = native_decoded.hash();

    // Two triangles forming a full-screen 8x8 quad (2x scale of a 4x4 guest target).
    let extent = TriangleTargetExtent {
        width: 8,
        height: 8,
    };
    // CombineParams::from_wire(w0, w1) for canonical N64 G_CC_DECALRGBA: (0 - 0) * 0 + TEXEL0.
    let combine_decal_rgba = CombineParams::from_wire(0x00FF_FFFF, 0xFFFC_F279);
    assert!(combine_decal_rgba.references_texels_in_first_cycle());

    let make_tri = |verts: [([f32; 4], [f32; 2]); 3]| TriangleFixture {
        vertices: verts.map(|(position, uv)| RasterVertex {
            position,
            uv,
            color: [1.0, 1.0, 1.0, 1.0],
        }),
        raster_params: TriangleRasterParams {
            resolution: [8.0, 8.0],
            screen_scale: [1.0, 1.0],
            screen_offset: [0.0, 0.0],
        },
        combine_params: combine_decal_rgba,
        extent,
        tmem,
        tile_binding,
        point_sampling: true,
        is_rect: false,
        sprite_filter: PresentationSpriteFilter::Off,
        depth_compare_enabled: false,
        depth_update_enabled: false,
        alpha_compare_mode: AlphaCompare::None,
        blend_color: Color4::from_wire(0),
        env_color: Color4::from_wire(0xFFFF_FFFF),
        prim_color: PrimColor::from_wire(0, 0xFFFF_FFFF),
        coverage_destination: CoverageDestination::Full,
        image_read_enabled: false,
        force_blend: false,
        antialias_enabled: false,
        coverage_times_alpha: false,
        alpha_coverage_select: false,
        blend_params: ResolvedFragmentBlendParams::NO_OP,
    };

    // Screen-space quad covering [0..8] x [0..8], UVs covering [0..4] in S10.5 (0.0..128.0).
    let fixtures = [
        make_tri([
            ([0.0, 0.0, 0.5, 1.0], [0.0, 0.0]),
            ([8.0, 0.0, 0.5, 1.0], [128.0, 0.0]),
            ([0.0, 8.0, 0.5, 1.0], [0.0, 128.0]),
        ]),
        make_tri([
            ([8.0, 0.0, 0.5, 1.0], [128.0, 0.0]),
            ([8.0, 8.0, 0.5, 1.0], [128.0, 128.0]),
            ([0.0, 8.0, 0.5, 1.0], [0.0, 128.0]),
        ]),
    ];

    let read_presentation_with = |pipe: &mut TrianglePipelineRenderer,
                                  draws: &[TriangleFixture],
                                  msaa: PresentationMsaa,
                                  pack: Option<&TexturePackControl>|
     -> Vec<u8> {
        let key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000)
                .unwrap()
                .address(0x1000)
                .unwrap(),
            ColorTargetExtent::try_new(8, 8).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        pipe.begin_geometry_span(key, extent, GeometrySpanSeed::Uniform([0, 0, 0, 255]));
        let padded_bpr = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = pipe.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("hd-texture-test-readback"),
            size: u64::from(padded_bpr) * u64::from(extent.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let raster = pipe
            .draw_presentation_resident_with_policy(
                draws,
                msaa,
                pack,
                crate::PresentationFidelity::default(),
                crate::vi_scanout::pass::ReadbackPolicy::SyncDiagnostic,
                |encoder, color| {
                    encoder.copy_texture_to_buffer(
                        color.as_image_copy(),
                        wgpu::TexelCopyBufferInfo {
                            buffer: &readback,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(padded_bpr),
                                rows_per_image: Some(extent.height),
                            },
                        },
                        color.size(),
                    );
                },
            )
            .expect("presentation draw");
        pipe.reset_geometry_span();
        assert_eq!(
            raster.status,
            crate::targets::PresentationStatusCheck::Checked(None)
        );

        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let poll_timeout = pipe.poll_timeout();
        pipe.device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(poll_timeout),
            })
            .unwrap();
        rx.recv_timeout(poll_timeout).unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let mut rgba = Vec::with_capacity(8 * 8 * 4);
        for row in 0..8usize {
            let start = row * padded_bpr as usize;
            rgba.extend_from_slice(&mapped[start..start + 8 * 4]);
        }
        drop(mapped);
        readback.unmap();
        rgba
    };

    let read_presentation =
        |pipe: &mut TrianglePipelineRenderer, pack: Option<&TexturePackControl>| -> Vec<u8> {
            read_presentation_with(pipe, &fixtures, PresentationMsaa::Off, pack)
        };

    let dir = TempDir::new("gpu-roundtrip");
    let rom_sha = RomSha256::try_new("c".repeat(64)).unwrap();
    let mut cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    cfg.dump_enabled = true;
    let pack = TexturePackControl::new();
    assert_eq!(pack.configure(cfg.clone()).unwrap(), 0);

    // Step A: Render with dump_enabled=true and NO override -> native RED + async PNG dump.
    let native_pixels = read_presentation(&mut pipeline, Some(&pack));
    for px in native_pixels.chunks_exact(4) {
        assert_eq!(px, &[255, 0, 0, 255], "native TMEM draw must be solid red");
    }
    assert!(pack.flush_dumps(Duration::from_secs(5)));
    let dumped_path = cfg.dump_dir.join(format!("{native_hash}.png"));
    assert!(
        dumped_path.is_file(),
        "async dumper must write {dumped_path:?}"
    );
    let dumped_img = decode_png(&fs::read(&dumped_path).unwrap()).unwrap();
    assert_eq!(dumped_img.hash(), native_hash);

    // Step B: Install 2x (8x8) HD PNG override with a unique per-texel coordinate
    // encoding `(x * 32, y * 32, 128, 255)` to pin exact UV centering with zero
    // half-texel shift.
    fs::create_dir_all(&cfg.override_dir).unwrap();
    let mut hd_png_rgba = Vec::with_capacity(8 * 8 * 4);
    for y in 0..8u8 {
        for x in 0..8u8 {
            hd_png_rgba.extend_from_slice(&[x * 32, y * 32, 128, 255]);
        }
    }
    fs::write(
        cfg.override_dir.join(format!("{native_hash}.png")),
        encode_rgba8_png(8, 8, &hd_png_rgba).unwrap(),
    )
    .unwrap();
    assert_eq!(pack.reload_overrides().unwrap(), 1);

    // First draw schedules the async decode off-thread and does not wait for it. The loader is
    // polled once per triangle, so the second triangle may bind a decode that finished during
    // this same draw: each pixel is native red (decode pending) or the exact HD texel (decode
    // done), never anything else. Waiting for the decode here would hide a stalled draw; the
    // fixed-order checks below cover the decoded state.
    let first_frame = read_presentation(&mut pipeline, Some(&pack));
    for (i, px) in first_frame.chunks_exact(4).enumerate() {
        let (x, y) = ((i % 8) as u8, (i / 8) as u8);
        let hd_texel = [x * 32, y * 32, 128, 255];
        assert!(
            px == [255, 0, 0, 255] || px == hd_texel,
            "initial frame pixel ({x},{y}) is {px:?}: must be native red while the override \
             decodes, or HD texel {hd_texel:?} once it has"
        );
    }
    assert!(pack.wait_for_pending_overrides(Duration::from_secs(5)));

    // Next draw uploads and binds the decoded HD PNG override with exact per-texel UVs.
    let hd_pixels = read_presentation(&mut pipeline, Some(&pack));
    for y in 0..8usize {
        for x in 0..8usize {
            let px = &hd_pixels[(y * 8 + x) * 4..(y * 8 + x + 1) * 4];
            let expected = [(x as u8) * 32, (y as u8) * 32, 128, 255];
            assert_eq!(
                px, &expected,
                "pixel ({x},{y}) must match exact HD texel without half-texel shift"
            );
        }
    }

    // Step C: Install multi-mip KTX2 override (YELLOW) -> KTX2 supersedes PNG on GPU.
    let yellow_mip0 = [255u8, 255, 0, 255].repeat(8 * 8);
    let yellow_mip1 = [255u8, 255, 0, 255].repeat(4 * 4);
    fs::write(
        cfg.override_dir.join(format!("{native_hash}.ktx2")),
        encode_ktx2_rgba8(8, 8, &[&yellow_mip0, &yellow_mip1], true).unwrap(),
    )
    .unwrap();
    assert_eq!(pack.reload_overrides().unwrap(), 1);
    let _ = read_presentation(&mut pipeline, Some(&pack));
    assert!(pack.wait_for_pending_overrides(Duration::from_secs(5)));
    let ktx2_pixels = read_presentation(&mut pipeline, Some(&pack));
    for px in ktx2_pixels.chunks_exact(4) {
        assert_eq!(
            px,
            &[255, 255, 0, 255],
            "KTX2 override must produce solid yellow"
        );
    }

    // Step D: Disable overrides -> presentation immediately reverts to native RED.
    pack.set_overrides_enabled(false);
    let reverted_pixels = read_presentation(&mut pipeline, Some(&pack));
    for px in reverted_pixels.chunks_exact(4) {
        assert_eq!(
            px,
            &[255, 0, 0, 255],
            "disabling overrides must revert to native red"
        );
    }

    // Step E: Exact single-sample guest path is structurally immune to HD overrides.
    pack.set_overrides_enabled(true);
    let _ = read_presentation(&mut pipeline, Some(&pack));
    assert!(pack.wait_for_pending_overrides(Duration::from_secs(5)));
    let exact_output = pipeline
        .submit_triangles(&fixtures)
        .expect("exact submit")
        .complete()
        .expect("exact readback");
    for px in exact_output.color_rgba8.chunks_exact(4) {
        assert_eq!(
            px,
            &[255, 0, 0, 255],
            "exact guest-RDRAM triangle pipeline must never sample HD overrides"
        );
    }

    // Step F: Bilinear (3D) 4x MSAA sampling with HD KTX2 override renders cleanly.
    let mut bilinear_fixtures = fixtures;
    for f in &mut bilinear_fixtures {
        f.point_sampling = false;
    }
    let bilinear_pixels = read_presentation_with(
        &mut pipeline,
        &bilinear_fixtures,
        PresentationMsaa::X4,
        Some(&pack),
    );
    for px in bilinear_pixels.chunks_exact(4) {
        assert_eq!(
            px,
            &[255, 255, 0, 255],
            "bilinear 4x MSAA KTX2 override must produce solid yellow"
        );
    }

    // Step G: Pin wrap, mirror, and repeat-then-clamp (`clamp_dim > base_dim`)
    // addressing in `hd_axis_uv` using an 8x8 HD override (left half GREEN,
    // right half BLUE) across S = 0..16 native texels (4 tile widths).
    let _ = fs::remove_file(cfg.override_dir.join(format!("{native_hash}.ktx2")));
    let mut split_rgba = Vec::with_capacity(8 * 8 * 4);
    for _y in 0..8 {
        for x in 0..8 {
            if x < 4 {
                split_rgba.extend_from_slice(&[0, 255, 0, 255]);
            } else {
                split_rgba.extend_from_slice(&[0, 0, 255, 255]);
            }
        }
    }
    fs::write(
        cfg.override_dir.join(format!("{native_hash}.png")),
        encode_rgba8_png(8, 8, &split_rgba).unwrap(),
    )
    .unwrap();
    assert_eq!(pack.reload_overrides().unwrap(), 1);
    let _ = read_presentation(&mut pipeline, Some(&pack));
    assert!(pack.wait_for_pending_overrides(Duration::from_secs(5)));

    let green = [0u8, 255, 0, 255];
    let blue = [0u8, 0, 255, 255];
    let make_uv_span_fixtures = |mode_s_clamp: u32, mode_s_mirror: u32, high_s: u32| {
        let mut tile = tile_binding;
        tile.mask_s = 2; // base_dim = 4 native texels
        tile.mode_s_clamp = mode_s_clamp;
        tile.mode_s_mirror = mode_s_mirror;
        tile.high_s = high_s;
        let mut tris = [
            make_tri([
                ([0.0, 0.0, 0.5, 1.0], [0.0, 0.0]),
                ([8.0, 0.0, 0.5, 1.0], [512.0, 0.0]), // 16.0 texels in S10.5
                ([0.0, 8.0, 0.5, 1.0], [0.0, 128.0]),
            ]),
            make_tri([
                ([8.0, 0.0, 0.5, 1.0], [512.0, 0.0]),
                ([8.0, 8.0, 0.5, 1.0], [512.0, 128.0]),
                ([0.0, 8.0, 0.5, 1.0], [0.0, 128.0]),
            ]),
        ];
        for tri in &mut tris {
            tri.tile_binding = tile;
        }
        tris
    };

    // G1: Pure wrap (mask_s=2, clamp=0, mirror=0) -> G, B, G, B, G, B, G, B.
    let wrap_tris = make_uv_span_fixtures(0, 0, 3 << 2);
    let wrap_px = read_presentation_with(
        &mut pipeline,
        &wrap_tris,
        PresentationMsaa::Off,
        Some(&pack),
    );
    let expected_wrap = [green, blue, green, blue, green, blue, green, blue];
    for x in 0..8usize {
        assert_eq!(
            &wrap_px[x * 4..(x + 1) * 4],
            &expected_wrap[x],
            "wrap mode mismatch at column {x}"
        );
    }

    // G2: Mirror (mask_s=2, clamp=0, mirror=1) -> G, B, B, G, G, B, B, G.
    let mirror_tris = make_uv_span_fixtures(0, 1, 3 << 2);
    let mirror_px = read_presentation_with(
        &mut pipeline,
        &mirror_tris,
        PresentationMsaa::Off,
        Some(&pack),
    );
    let expected_mirror = [green, blue, blue, green, green, blue, blue, green];
    for x in 0..8usize {
        assert_eq!(
            &mirror_px[x * 4..(x + 1) * 4],
            &expected_mirror[x],
            "mirror mode mismatch at column {x}"
        );
    }

    // G3: Repeat-then-clamp (mask_s=2, clamp=1, high_s=7<<2 => clamp_dim=8 > base_dim=4):
    // S in [0..8) wraps G, B, G, B; S >= 8 clamps to 7.5 (2nd repeat right half = BLUE).
    let clamp_repeat_tris = make_uv_span_fixtures(1, 0, 7 << 2);
    let clamp_repeat_px = read_presentation_with(
        &mut pipeline,
        &clamp_repeat_tris,
        PresentationMsaa::Off,
        Some(&pack),
    );
    let expected_clamp_repeat = [green, blue, green, blue, blue, blue, blue, blue];
    for x in 0..8usize {
        assert_eq!(
            &clamp_repeat_px[x * 4..(x + 1) * 4],
            &expected_clamp_repeat[x],
            "repeat-then-clamp mode mismatch at column {x}"
        );
    }
}

#[test]
fn reserved_tile_formats_require_a_tlut_and_match_rdram() {
    let indices = [0, 1, 2, 3, 3, 2, 1, 0];
    let mut tmem = empty_tmem();
    write_tmem_row_bytes(&mut tmem, 0, 1, 0, &indices[..4], true);
    write_tmem_row_bytes(&mut tmem, 0, 1, 1, &indices[4..], true);
    let mut palette = [0u16; 256];
    for (index, entry) in [(0u8, 0xf801), (1, 0x07c1), (2, 0x003f), (3, 0xffff)] {
        palette[usize::from(index)] = entry;
        write_tmem_tlut_entry(&mut tmem, index, entry);
    }

    for format in 5..=7 {
        for (mode, lut) in [
            (TLUT_MODE_RGBA16, TextureLutMode::Rgba16),
            (TLUT_MODE_IA16, TextureLutMode::Ia16),
        ] {
            let tile = make_tile_binding(0, 1, 4, 2, format, 1, 0, mode);
            let expected = decode_rdram_texture(
                &indices,
                ImageFormat::from_wire(format),
                PixelSize::Bits8,
                4,
                2,
                4,
                Some((lut, &palette)),
                0,
            )
            .unwrap();
            assert_eq!(decode_tmem_tile(&tmem, tile).unwrap().0, expected);
        }
        let tile = make_tile_binding(0, 1, 4, 2, format, 1, 0, TLUT_MODE_DISABLED);
        assert!(matches!(
            decode_tmem_tile(&tmem, tile),
            Err(TexturePackError::UnsupportedTileFormat {
                format: actual,
                pixel_size: 1,
                lut_mode: TLUT_MODE_DISABLED,
            }) if actual == format
        ));
    }
    for format in [8, u32::MAX] {
        let tile = make_tile_binding(0, 1, 4, 2, format, 1, 0, TLUT_MODE_RGBA16);
        assert!(matches!(
            decode_tmem_tile(&tmem, tile),
            Err(TexturePackError::UnsupportedTileFormat { format: actual, .. }) if actual == format
        ));
    }
}

#[test]
fn staged_index_validates_keys_dimensions_bounds_malformed_symlinks_archives_and_conflicts() {
    let dir = TempDir::new("staged-validation");
    let outside = TempDir::new("staged-outside");
    let rom_sha = RomSha256::try_new("f".repeat(64)).unwrap();
    let cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    fs::create_dir_all(&cfg.override_dir).unwrap();

    let hash_a = TextureHash::from_rgba8(2, 2, &[10u8; 16]).unwrap();
    let hash_b = TextureHash::from_rgba8(2, 2, &[20u8; 16]).unwrap();
    let hash_c = TextureHash::from_rgba8(2, 2, &[30u8; 16]).unwrap();
    let hash_d = TextureHash::from_rgba8(2, 2, &[40u8; 16]).unwrap();

    let png_a = encode_rgba8_png(4, 4, &[100u8; 64]).unwrap();
    let ktx_a = encode_ktx2_rgba8(4, 4, &[&[200u8; 64]], true).unwrap();
    let png_b = encode_rgba8_png(2, 2, &[50u8; 16]).unwrap();

    // Step 1: Valid pack with KTX2-vs-PNG conflict + non-blocking InvalidKey + UnsupportedArchive.
    fs::write(cfg.override_dir.join(format!("{hash_a}.png")), &png_a).unwrap();
    fs::write(cfg.override_dir.join(format!("{hash_a}.ktx2")), &ktx_a).unwrap();
    fs::write(cfg.override_dir.join(format!("{hash_b}.png")), &png_b).unwrap();
    fs::write(cfg.override_dir.join("not_a_hash.png"), &png_b).unwrap();
    fs::write(cfg.override_dir.join("UPPERCASE.ktx2"), &ktx_a).unwrap();
    fs::write(cfg.override_dir.join("bundle.zip"), b"PK\x03\x04").unwrap();
    fs::write(cfg.override_dir.join("cache.htc"), b"HTC").unwrap();
    fs::write(cfg.override_dir.join("README.txt"), b"docs").unwrap();

    let control = TexturePackControl::new();
    assert_eq!(control.configure(cfg.clone()).unwrap(), 2);
    assert!(control.wait_for_boot_staging(Duration::from_secs(5)));
    let active_gen = control.overrides_generation();
    let diag = control.diagnostics();
    let report = diag.active_report.expect("active report");
    assert_eq!(report.matched.len(), 2);
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].hash, hash_a);
    assert_eq!(report.conflicts[0].winner_file, format!("{hash_a}.ktx2"));
    assert_eq!(report.conflicts[0].shadowed_file, format!("{hash_a}.png"));
    assert_eq!(report.invalid.len(), 4);
    assert!(report.invalid.iter().any(|i| i.file_name == "not_a_hash.png"
        && matches!(i.reason, InvalidTextureFileReason::InvalidKey { .. })));
    assert!(report.invalid.iter().any(|i| i.file_name == "UPPERCASE.ktx2"
        && matches!(i.reason, InvalidTextureFileReason::InvalidKey { .. })));
    assert!(report.invalid.iter().any(|i| i.file_name == "bundle.zip"
        && matches!(i.reason, InvalidTextureFileReason::UnsupportedArchive { .. })));
    assert!(report.invalid.iter().any(|i| i.file_name == "cache.htc"
        && matches!(i.reason, InvalidTextureFileReason::UnsupportedArchive { .. })));
    assert!(!report.has_blocking_errors());

    // Step 2: Corrupt PNG -> blocking MalformedImage -> commit rejects & preserves previous gen!
    let corrupt_path = cfg.override_dir.join(format!("{hash_c}.png"));
    let mut bad_crc = png_b.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    fs::write(&corrupt_path, &bad_crc).unwrap();
    let staged = control
        .stage_override_dir(&cfg.override_dir, None, false)
        .unwrap();
    assert!(staged.has_blocking_errors());
    assert!(matches!(
        control.commit_staged(staged),
        Err(TexturePackError::ValidationRejected { count: 1, .. })
    ));
    assert_eq!(control.overrides_generation(), active_gen);
    assert_eq!(control.indexed_override_count(), 2);
    let rejected = control
        .diagnostics()
        .last_rejected_report
        .expect("rejected report");
    assert!(rejected.invalid.iter().any(|i| {
        i.file_name == format!("{hash_c}.png")
            && matches!(i.reason, InvalidTextureFileReason::MalformedImage { .. })
    }));
    fs::remove_file(&corrupt_path).unwrap();

    // Step 3: Oversized dimensions in PNG IHDR (> 4096) -> blocking InvalidDimensions!
    let oversized_path = cfg.override_dir.join(format!("{hash_d}.png"));
    let oversized_png = make_raw_png(MAX_OVERRIDE_TEXTURE_DIM + 1, 1, 8, 6, 0, None, None, &[0]);
    fs::write(&oversized_path, &oversized_png).unwrap();
    let staged = control
        .stage_override_dir(&cfg.override_dir, None, false)
        .unwrap();
    assert!(matches!(
        control.commit_staged(staged),
        Err(TexturePackError::ValidationRejected { count: 1, .. })
    ));
    assert_eq!(control.overrides_generation(), active_gen);
    let rejected = control
        .diagnostics()
        .last_rejected_report
        .expect("rejected report");
    assert!(rejected.invalid.iter().any(|i| {
        i.file_name == format!("{hash_d}.png")
            && matches!(
                i.reason,
                InvalidTextureFileReason::InvalidDimensions {
                    width,
                    height: 1,
                    ..
                } if width == MAX_OVERRIDE_TEXTURE_DIM + 1
            )
    }));
    fs::remove_file(&oversized_path).unwrap();

    // Step 4: Symlink escaping pack root -> blocking UnsafePath; intra-pack symlink allowed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside_file = outside.path().join("secret.png");
        fs::write(&outside_file, &png_b).unwrap();
        let escape_link = cfg.override_dir.join(format!("{hash_c}.png"));
        symlink(&outside_file, &escape_link).unwrap();
        let staged = control
            .stage_override_dir(&cfg.override_dir, None, false)
            .unwrap();
        assert!(matches!(
            control.commit_staged(staged),
            Err(TexturePackError::ValidationRejected { count: 1, .. })
        ));
        assert_eq!(control.overrides_generation(), active_gen);
        let rejected = control
            .diagnostics()
            .last_rejected_report
            .expect("rejected report");
        assert!(rejected.invalid.iter().any(|i| {
            i.file_name == format!("{hash_c}.png")
                && matches!(i.reason, InvalidTextureFileReason::UnsafePath { .. })
        }));
        fs::remove_file(&escape_link).unwrap();

        // Intra-pack symlink pointing to a regular file inside the pack succeeds cleanly.
        let intra_link = cfg.override_dir.join(format!("{hash_c}.png"));
        symlink(cfg.override_dir.join(format!("{hash_b}.png")), &intra_link).unwrap();
        let staged = control
            .stage_override_dir(&cfg.override_dir, None, false)
            .unwrap();
        let committed = control.commit_staged(staged).unwrap();
        assert_eq!(committed.matched.len(), 3);
        assert_ne!(control.overrides_generation(), active_gen);
        assert!(control.diagnostics().last_rejected_report.is_none());
    }
    let _ = outside;

    // Step 5: Directly staging an archive file fails loudly with UnsupportedArchive.
    let archive = dir.path().join("pack.nrm");
    fs::write(&archive, b"NRM").unwrap();
    assert!(matches!(
        control.stage_override_dir(&archive, None, false),
        Err(TexturePackError::UnsupportedArchive { ref extension, .. }) if extension == "nrm"
    ));
}

#[test]
fn staging_rejects_unsupported_archives_and_nested_rtz() {
    let dir = TempDir::new("staged-rtz");
    let control = TexturePackControl::new();
    assert_eq!(
        unsupported_archive_extension(Path::new("pack.htc")).as_deref(),
        Some("htc")
    );
    assert_eq!(
        unsupported_archive_extension(Path::new("PACK.7Z")).as_deref(),
        Some("7z")
    );
    assert!(is_supported_pack_archive_extension(Path::new("pack.rtz")));
    assert!(is_supported_pack_archive_extension(Path::new("PACK.ZIP")));

    // Unsupported archive (.htc) fails loudly with UnsupportedArchive.
    let htc_file = dir.path().join("community.htc");
    fs::write(&htc_file, b"HTC!").unwrap();
    assert!(matches!(
        control.stage_override_dir(&htc_file, None, false),
        Err(TexturePackError::UnsupportedArchive { ref extension, .. }) if extension == "htc"
    ));

    // Malformed .rtz archive fails loudly with ZipArchive error (never silently ignored).
    let bad_rtz = dir.path().join("broken.rtz");
    fs::write(&bad_rtz, b"PK\x03\x04").unwrap();
    assert!(matches!(
        control.stage_override_dir(&bad_rtz, None, false),
        Err(TexturePackError::ZipArchive(_))
    ));

    // Nested .rtz inside a directory is never auto-extracted.
    let pack_dir = dir.path().join("folder");
    fs::create_dir(&pack_dir).unwrap();
    fs::write(pack_dir.join("nested.rtz"), b"PK\x03\x04").unwrap();
    let staged = control
        .stage_override_dir(&pack_dir, None, false)
        .unwrap();
    assert!(staged.report().invalid.iter().any(|item| {
        item.file_name == "nested.rtz"
            && matches!(
                item.reason,
                InvalidTextureFileReason::UnsupportedArchive { ref extension } if extension == "rtz"
            )
    }));
}

#[test]
fn staged_reindex_cancellation_barrier_preserves_previous_generation() {
    use std::sync::{Arc, Barrier};

    let dir = TempDir::new("staged-cancel");
    let rom_sha = RomSha256::try_new("9".repeat(64)).unwrap();
    let cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    fs::create_dir_all(&cfg.override_dir).unwrap();

    let hash_a = TextureHash::from_rgba8(2, 2, &[1u8; 16]).unwrap();
    let hash_b = TextureHash::from_rgba8(2, 2, &[2u8; 16]).unwrap();
    let png = encode_rgba8_png(2, 2, &[99u8; 16]).unwrap();
    fs::write(cfg.override_dir.join(format!("{hash_a}.png")), &png).unwrap();

    let control = TexturePackControl::new();
    assert_eq!(control.configure(cfg.clone()).unwrap(), 1);
    assert!(control.wait_for_boot_staging(Duration::from_secs(5)));
    let initial_gen = control.overrides_generation();

    // Add a second file, then pause mid-staging on a barrier and cancel from the caller.
    fs::write(cfg.override_dir.join(format!("{hash_b}.png")), &png).unwrap();
    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let cancel = Arc::new(AtomicBool::new(false));

    let entered_w = Arc::clone(&entered);
    let resume_w = Arc::clone(&resume);
    let cancel_w = Arc::clone(&cancel);
    let override_dir = cfg.override_dir.clone();
    let worker = thread::spawn(move || {
        let mut paused = false;
        TexturePackIndex::stage_dir_with_hook(
            &override_dir,
            None,
            Some(&cancel_w),
            false,
            &mut |_| {
                if !paused {
                    paused = true;
                    entered_w.wait();
                    resume_w.wait();
                }
            },
        )
    });

    entered.wait();
    cancel.store(true, Ordering::Release);
    resume.wait();

    assert!(matches!(
        worker.join().unwrap(),
        Err(TexturePackError::StagingCanceled)
    ));
    assert_eq!(control.overrides_generation(), initial_gen);
    assert_eq!(control.indexed_override_count(), 1);

    // Even if staging finished before cancel was observed, `commit_staged_if_not_canceled`
    // refuses the commit under `commit_lock` and keeps `initial_gen` intact.
    let staged = control
        .stage_override_dir(&cfg.override_dir, None, false)
        .unwrap();
    assert_eq!(staged.matched_count(), 2);
    assert!(matches!(
        control.commit_staged_if_not_canceled(staged, &cancel),
        Err(TexturePackError::StagingCanceled)
    ));
    assert_eq!(control.overrides_generation(), initial_gen);
    assert_eq!(control.indexed_override_count(), 1);
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn end_to_end_synthetic_tile_dump_override_hot_reload_malformed_conflict_palette_disable() {
    use crate::state::{AlphaCompare, Color4, CoverageDestination, PrimColor};
    use crate::targets::{
        ColorTargetExtent, ColorTargetFormat, ColorTargetKey, GeometrySpanSeed, RasterVertex,
        ResolvedFragmentBlendParams, TriangleFixture, TrianglePipelineDeviceOutcome,
        TrianglePipelineRenderer, TriangleRasterParams, TriangleTargetExtent,
        UninitializedTrianglePipeline,
    };
    use crate::{CombineParams, HeadlessBackend, PresentationMsaa, PresentationSpriteFilter};

    let outcome = pollster::block_on(
        UninitializedTrianglePipeline::new(HeadlessBackend::default()).request(),
    )
    .expect("request GPU pipeline");
    let TrianglePipelineDeviceOutcome::Ready(mut pipeline) = outcome else {
        panic!("host-gpu-tests requires an available GPU adapter");
    };
    let extent = TriangleTargetExtent {
        width: 8,
        height: 8,
    };
    let combine_decal_rgba = CombineParams::from_wire(0x00FF_FFFF, 0xFFFC_F279);
    assert!(combine_decal_rgba.references_texels_in_first_cycle());

    // Build a synthetic 4x4 CI4 tile with two distinct TLUT palette variants:
    // Palette A (solid RED) and Palette B (solid BLUE), sharing identical TMEM
    // texel index bytes in low-half TMEM.
    let build_ci4_tmem = |tlut_rgba16: u16| -> TmemGpuProjection {
        let mut tmem = empty_tmem();
        let row_bytes = [0x00u8; 2]; // 4 texels * 4-bit index 0
        for row in 0..4u32 {
            write_tmem_row_bytes(&mut tmem, 0, 1, row, &row_bytes, true);
        }
        write_tmem_tlut_entry(&mut tmem, 0, tlut_rgba16);
        tmem
    };
    let tmem_pal_a = build_ci4_tmem(0xF801); // RGBA16 solid RED
    let tmem_pal_b = build_ci4_tmem(0x003F); // RGBA16 solid BLUE
    let tile_binding = make_tile_binding(0, 1, 4, 4, 2, 0, 0, TLUT_MODE_RGBA16);

    let (decoded_a, _) = decode_tmem_tile(&tmem_pal_a, tile_binding).unwrap();
    let (decoded_b, _) = decode_tmem_tile(&tmem_pal_b, tile_binding).unwrap();
    let hash_a = decoded_a.hash();
    let hash_b = decoded_b.hash();
    assert_ne!(
        hash_a, hash_b,
        "CI4 palette variants must produce distinct fn64 texture hashes"
    );

    let make_fixtures = |tmem: TmemGpuProjection| -> [TriangleFixture; 2] {
        let make_tri = |verts: [([f32; 4], [f32; 2]); 3]| TriangleFixture {
            vertices: verts.map(|(position, uv)| RasterVertex {
                position,
                uv,
                color: [1.0, 1.0, 1.0, 1.0],
            }),
            raster_params: TriangleRasterParams {
                resolution: [8.0, 8.0],
                screen_scale: [1.0, 1.0],
                screen_offset: [0.0, 0.0],
            },
            combine_params: combine_decal_rgba,
            extent,
            tmem,
            tile_binding,
            point_sampling: true,
            is_rect: false,
            sprite_filter: PresentationSpriteFilter::Off,
            depth_compare_enabled: false,
            depth_update_enabled: false,
            alpha_compare_mode: AlphaCompare::None,
            blend_color: Color4::from_wire(0),
            env_color: Color4::from_wire(0xFFFF_FFFF),
            prim_color: PrimColor::from_wire(0, 0xFFFF_FFFF),
            coverage_destination: CoverageDestination::Full,
            image_read_enabled: false,
            force_blend: false,
            antialias_enabled: false,
            coverage_times_alpha: false,
            alpha_coverage_select: false,
            blend_params: ResolvedFragmentBlendParams::NO_OP,
        };
        [
            make_tri([
                ([0.0, 0.0, 0.5, 1.0], [0.0, 0.0]),
                ([8.0, 0.0, 0.5, 1.0], [128.0, 0.0]),
                ([0.0, 8.0, 0.5, 1.0], [0.0, 128.0]),
            ]),
            make_tri([
                ([8.0, 0.0, 0.5, 1.0], [128.0, 0.0]),
                ([8.0, 8.0, 0.5, 1.0], [128.0, 128.0]),
                ([0.0, 8.0, 0.5, 1.0], [0.0, 128.0]),
            ]),
        ]
    };

    let fixtures_a = make_fixtures(tmem_pal_a);
    let fixtures_b = make_fixtures(tmem_pal_b);

    let read_exact_guest =
        |pipe: &mut TrianglePipelineRenderer, draws: &[TriangleFixture]| -> Vec<u8> {
            pipe.submit_triangles(draws)
                .expect("exact submit")
                .complete()
                .expect("exact readback")
                .color_rgba8
        };

    let read_presentation = |pipe: &mut TrianglePipelineRenderer,
                             draws: &[TriangleFixture],
                             pack: Option<&TexturePackControl>|
     -> Vec<u8> {
        let key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000)
                .unwrap()
                .address(0x1000)
                .unwrap(),
            ColorTargetExtent::try_new(8, 8).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        pipe.begin_geometry_span(key, extent, GeometrySpanSeed::Uniform([0, 0, 0, 255]));
        let padded_bpr = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = pipe.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("f1-e2e-readback"),
            size: u64::from(padded_bpr) * u64::from(extent.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let raster = pipe
            .draw_presentation_resident_with_policy(
                draws,
                PresentationMsaa::Off,
                pack,
                crate::PresentationFidelity::default(),
                crate::vi_scanout::pass::ReadbackPolicy::SyncDiagnostic,
                |encoder, color| {
                    encoder.copy_texture_to_buffer(
                        color.as_image_copy(),
                        wgpu::TexelCopyBufferInfo {
                            buffer: &readback,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(padded_bpr),
                                rows_per_image: Some(extent.height),
                            },
                        },
                        color.size(),
                    );
                },
            )
            .expect("presentation draw");
        pipe.reset_geometry_span();
        assert_eq!(
            raster.status,
            crate::targets::PresentationStatusCheck::Checked(None)
        );
        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let poll_timeout = pipe.poll_timeout();
        pipe.device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(poll_timeout),
            })
            .unwrap();
        rx.recv_timeout(poll_timeout).unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let mut rgba = Vec::with_capacity(8 * 8 * 4);
        for row in 0..8usize {
            let start = row * padded_bpr as usize;
            rgba.extend_from_slice(&mapped[start..start + 8 * 4]);
        }
        drop(mapped);
        readback.unmap();
        rgba
    };

    let assert_all_pixels = |rgba: &[u8], expected: [u8; 4], context: &str| {
        for px in rgba.chunks_exact(4) {
            assert_eq!(px, &expected, "{context}");
        }
    };

    // Baseline native guest bytes (must remain bit-identical across every phase).
    let baseline_guest_a = read_exact_guest(&mut pipeline, &fixtures_a);
    let baseline_guest_b = read_exact_guest(&mut pipeline, &fixtures_b);
    assert_all_pixels(&baseline_guest_a, [255, 0, 0, 255], "baseline guest pal A");
    assert_all_pixels(&baseline_guest_b, [0, 0, 255, 255], "baseline guest pal B");

    let dir = TempDir::new("f1-e2e-lifecycle");
    let rom_sha = RomSha256::try_new("e".repeat(64)).unwrap();
    let mut cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    cfg.dump_enabled = true;
    let pack = TexturePackControl::new();
    assert_eq!(pack.configure(cfg.clone()).unwrap(), 0);

    // 1. DUMP: Render both palette variants -> live dump progress writes 2 distinct PNGs.
    let dump_pres_a = read_presentation(&mut pipeline, &fixtures_a, Some(&pack));
    let dump_pres_b = read_presentation(&mut pipeline, &fixtures_b, Some(&pack));
    assert_all_pixels(&dump_pres_a, [255, 0, 0, 255], "dump phase pal A native");
    assert_all_pixels(&dump_pres_b, [0, 0, 255, 255], "dump phase pal B native");
    assert!(pack.flush_dumps(Duration::from_secs(5)));
    let stats = pack.stats();
    assert_eq!(stats.dumped_count, 2);
    assert_eq!(stats.error_count, 0);
    assert_eq!(
        decode_png(&fs::read(cfg.dump_dir.join(format!("{hash_a}.png"))).unwrap())
            .unwrap()
            .hash(),
        hash_a
    );
    assert_eq!(
        decode_png(&fs::read(cfg.dump_dir.join(format!("{hash_b}.png"))).unwrap())
            .unwrap()
            .hash(),
        hash_b
    );
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_a), baseline_guest_a);
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_b), baseline_guest_b);

    // 2. OVERRIDE: Install distinct 2x HD PNGs for both palette variants.
    fs::create_dir_all(&cfg.override_dir).unwrap();
    let green = [0u8, 255, 0, 255];
    let cyan = [0u8, 255, 255, 255];
    let magenta = [255u8, 0, 255, 255];
    let yellow = [255u8, 255, 0, 255];
    fs::write(
        cfg.override_dir.join(format!("{hash_a}.png")),
        encode_rgba8_png(8, 8, &green.repeat(64)).unwrap(),
    )
    .unwrap();
    fs::write(
        cfg.override_dir.join(format!("{hash_b}.png")),
        encode_rgba8_png(8, 8, &cyan.repeat(64)).unwrap(),
    )
    .unwrap();
    let staged = pack
        .stage_override_dir(&cfg.override_dir, None, false)
        .unwrap();
    let report = pack.commit_staged(staged).unwrap();
    assert_eq!(report.matched.len(), 2);
    let _ = read_presentation(&mut pipeline, &fixtures_a, Some(&pack));
    let _ = read_presentation(&mut pipeline, &fixtures_b, Some(&pack));
    assert!(pack.wait_for_pending_overrides(Duration::from_secs(5)));
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_a, Some(&pack)),
        green,
        "override v1 pal A -> green",
    );
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_b, Some(&pack)),
        cyan,
        "override v1 pal B -> cyan",
    );
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_a), baseline_guest_a);
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_b), baseline_guest_b);

    // 3. HOT-RELOAD: Update Palette A PNG to v2 MAGENTA and atomically swap.
    fs::write(
        cfg.override_dir.join(format!("{hash_a}.png")),
        encode_rgba8_png(8, 8, &magenta.repeat(64)).unwrap(),
    )
    .unwrap();
    let gen_before_reload = pack.overrides_generation();
    let staged = pack
        .stage_override_dir(&cfg.override_dir, None, false)
        .unwrap();
    pack.commit_staged(staged).unwrap();
    let gen_v2 = pack.overrides_generation();
    assert_ne!(gen_v2, gen_before_reload);
    let _ = read_presentation(&mut pipeline, &fixtures_a, Some(&pack));
    let _ = read_presentation(&mut pipeline, &fixtures_b, Some(&pack));
    assert!(pack.wait_for_pending_overrides(Duration::from_secs(5)));
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_a, Some(&pack)),
        magenta,
        "hot-reload v2 pal A -> magenta",
    );
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_b, Some(&pack)),
        cyan,
        "hot-reload v2 pal B -> cyan",
    );

    // 4. MALFORMED FILE REJECTION (previous working generation v2 preserved!).
    fs::write(
        cfg.override_dir.join(format!("{hash_a}.png")),
        b"not a valid png file",
    )
    .unwrap();
    let bad_staged = pack
        .stage_override_dir(&cfg.override_dir, None, false)
        .unwrap();
    assert!(bad_staged.has_blocking_errors());
    assert!(matches!(
        pack.commit_staged(bad_staged),
        Err(TexturePackError::ValidationRejected { count: 1, .. })
    ));
    assert_eq!(
        pack.overrides_generation(),
        gen_v2,
        "rejected malformed reload must preserve previous generation"
    );
    let diag = pack.diagnostics();
    let rejected = diag.last_rejected_report.expect("rejected diagnostics");
    assert!(rejected.invalid.iter().any(|item| {
        item.file_name == format!("{hash_a}.png")
            && matches!(item.reason, InvalidTextureFileReason::MalformedImage { .. })
    }));
    // GPU keeps rendering the preserved v2 generation without interruption!
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_a, Some(&pack)),
        magenta,
        "preserved v2 pal A stays magenta after malformed reload",
    );
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_b, Some(&pack)),
        cyan,
        "preserved v2 pal B stays cyan after malformed reload",
    );
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_a), baseline_guest_a);
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_b), baseline_guest_b);

    // 5. DUPLICATE / KTX2-VS-PNG CONFLICT REPORTING: Restore valid PNG and add KTX2 (YELLOW).
    fs::write(
        cfg.override_dir.join(format!("{hash_a}.png")),
        encode_rgba8_png(8, 8, &magenta.repeat(64)).unwrap(),
    )
    .unwrap();
    let yellow_mip0 = yellow.repeat(8 * 8);
    let yellow_mip1 = yellow.repeat(4 * 4);
    fs::write(
        cfg.override_dir.join(format!("{hash_a}.ktx2")),
        encode_ktx2_rgba8(8, 8, &[&yellow_mip0, &yellow_mip1], true).unwrap(),
    )
    .unwrap();
    fs::write(cfg.override_dir.join("invalid_name.png"), b"ignored").unwrap();
    let staged_conflict = pack
        .stage_override_dir(&cfg.override_dir, None, false)
        .unwrap();
    let conflict_report = pack.commit_staged(staged_conflict).unwrap();
    assert_eq!(conflict_report.matched.len(), 2);
    assert_eq!(conflict_report.conflicts.len(), 1);
    assert_eq!(conflict_report.conflicts[0].hash, hash_a);
    assert_eq!(
        conflict_report.conflicts[0].winner_file,
        format!("{hash_a}.ktx2")
    );
    assert_eq!(
        conflict_report.conflicts[0].shadowed_file,
        format!("{hash_a}.png")
    );
    assert_eq!(conflict_report.invalid.len(), 1);
    assert_eq!(conflict_report.invalid[0].file_name, "invalid_name.png");
    let _ = read_presentation(&mut pipeline, &fixtures_a, Some(&pack));
    let _ = read_presentation(&mut pipeline, &fixtures_b, Some(&pack));
    assert!(pack.wait_for_pending_overrides(Duration::from_secs(5)));
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_a, Some(&pack)),
        yellow,
        "KTX2 conflict winner pal A -> yellow",
    );
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_b, Some(&pack)),
        cyan,
        "pal B remains cyan alongside pal A KTX2 override",
    );
    assert_eq!(pack.diagnostics().loaded_override_count, 2);
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_a), baseline_guest_a);
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_b), baseline_guest_b);

    // 6. DISABLE: Reverts presentation to native colors while keeping index and exact guest bytes intact.
    pack.set_overrides_enabled(false);
    assert_eq!(pack.indexed_override_count(), 2);
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_a, Some(&pack)),
        [255, 0, 0, 255],
        "disabled pal A reverts to native red",
    );
    assert_all_pixels(
        &read_presentation(&mut pipeline, &fixtures_b, Some(&pack)),
        [0, 0, 255, 255],
        "disabled pal B reverts to native blue",
    );
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_a), baseline_guest_a);
    assert_eq!(read_exact_guest(&mut pipeline, &fixtures_b), baseline_guest_b);
    assert_eq!(
        tmem_pal_a.bytes,
        build_ci4_tmem(0xF801).bytes,
        "native TMEM bytes remain immutable"
    );
    assert_eq!(
        tmem_pal_b.bytes,
        build_ci4_tmem(0x003F).bytes,
        "native TMEM bytes remain immutable"
    );
}

#[test]
fn configure_defers_codec_decoding_off_boot_thread_and_enforces_blocking_rejections() {
    let dir = TempDir::new("boot-nonblocking");
    let rom_sha = RomSha256::try_new("7".repeat(64)).unwrap();
    let mut cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    fs::create_dir_all(&cfg.override_dir).unwrap();

    let hash_a = TextureHash::from_rgba8(2, 2, &[11u8; 16]).unwrap();
    let hash_b = TextureHash::from_rgba8(2, 2, &[22u8; 16]).unwrap();
    let valid_png = encode_rgba8_png(4, 4, &[123u8; 64]).unwrap();
    fs::write(cfg.override_dir.join(format!("{hash_a}.png")), &valid_png).unwrap();

    // 1. When overrides_enabled is false, configure() performs zero scanning/decoding
    // and returns Ok(0); enabling overrides later triggers off-thread boot staging.
    cfg.overrides_enabled = false;
    let control_disabled = TexturePackControl::new();
    let rev_before = control_disabled.diagnostics_revision();
    assert_eq!(control_disabled.configure(cfg.clone()).unwrap(), 0);
    assert_eq!(control_disabled.indexed_override_count(), 0);
    assert!(control_disabled.diagnostics().active_report.is_none());
    assert!(control_disabled.diagnostics_revision() > rev_before);

    control_disabled.set_overrides_enabled(true);
    assert!(control_disabled.wait_for_boot_staging(Duration::from_secs(5)));
    assert_eq!(control_disabled.indexed_override_count(), 1);
    let active = control_disabled
        .diagnostics()
        .active_report
        .expect("lazy boot staging populated active_report");
    assert_eq!(active.matched.len(), 1);
    assert_eq!((active.matched[0].width, active.matched[0].height), (4, 4));

    // 2. When overrides_enabled is true and a corrupt PNG exists alongside a valid PNG:
    // configure() does NOT decode payloads on the caller thread (so it returns without
    // error), and background boot staging then catches the corrupt PNG and rejects it
    // identically to reload (clearing the unvalidated index and recording last_rejected_report).
    fs::write(
        cfg.override_dir.join(format!("{hash_b}.png")),
        b"corrupt png payload not decoded on boot thread",
    )
    .unwrap();
    cfg.overrides_enabled = true;
    let control_corrupt = TexturePackControl::new();
    let ready_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ready_hits_cb = std::sync::Arc::clone(&ready_hits);
    control_corrupt.set_on_override_ready(move || {
        ready_hits_cb.fetch_add(1, Ordering::Relaxed);
    });
    // Caller thread returns immediately with metadata count (no synchronous PNG decode).
    let meta_count = control_corrupt.configure(cfg.clone()).unwrap();
    assert_eq!(meta_count, 2);
    // Background boot validation finishes off-thread, catches the corrupt file, and
    // rolls back to 0 active overrides with blocking rejection diagnostics.
    assert!(control_corrupt.wait_for_boot_staging(Duration::from_secs(5)));
    assert_eq!(control_corrupt.indexed_override_count(), 0);
    assert!(ready_hits.load(Ordering::Relaxed) >= 1);
    let diag = control_corrupt.diagnostics();
    assert!(diag.active_report.is_none());
    let rejected = diag
        .last_rejected_report
        .expect("boot staging must record rejected report identically to reload");
    assert!(rejected.invalid.iter().any(|item| {
        item.file_name == format!("{hash_b}.png")
            && matches!(item.reason, InvalidTextureFileReason::MalformedImage { .. })
    }));

    // 3. Removing the corrupt file and configuring with a valid pack populates exact
    // dimensions off-thread and keeps index_state generation coupled with overrides_generation.
    fs::remove_file(cfg.override_dir.join(format!("{hash_b}.png"))).unwrap();
    let rev_before_valid = control_corrupt.diagnostics_revision();
    assert_eq!(control_corrupt.configure(cfg.clone()).unwrap(), 1);
    assert!(control_corrupt.wait_for_boot_staging(Duration::from_secs(5)));
    assert!(control_corrupt.diagnostics_revision() > rev_before_valid);
    let diag_ok = control_corrupt.diagnostics();
    assert!(diag_ok.last_rejected_report.is_none());
    let active_ok = diag_ok.active_report.expect("validated active report");
    assert_eq!((active_ok.matched[0].width, active_ok.matched[0].height), (4, 4));
    assert_eq!(
        control_corrupt.overrides_generation(),
        control_corrupt
            .0
            .index_state
            .read()
            .unwrap()
            .generation
    );
}

#[test]
fn rejected_commit_preserves_deferred_boot_stage_when_overrides_start_disabled() {
    let dir = TempDir::new("reject-keeps-deferred-boot");
    let rom_sha = RomSha256::try_new("5".repeat(64)).unwrap();
    let mut cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    cfg.overrides_enabled = false;
    fs::create_dir_all(&cfg.override_dir).unwrap();

    let hash_a = TextureHash::from_rgba8(2, 2, &[42u8; 16]).unwrap();
    let valid_png = encode_rgba8_png(4, 4, &[88u8; 64]).unwrap();
    fs::write(cfg.override_dir.join(format!("{hash_a}.png")), &valid_png).unwrap();

    let bad_dir = dir.path().join("bad_external_pack");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(bad_dir.join(format!("{hash_a}.png")), b"corrupt png").unwrap();

    let control = TexturePackControl::new();
    assert_eq!(control.configure(cfg).unwrap(), 0);
    assert!(control.0.initial_stage_pending.load(Ordering::Acquire));

    // A rejected commit of an external malformed folder must NOT clear
    // `initial_stage_pending`.
    let bad_staged = control.stage_override_dir(&bad_dir, None, false).unwrap();
    assert!(matches!(
        control.commit_staged(bad_staged),
        Err(TexturePackError::ValidationRejected { count: 1, .. })
    ));
    assert!(control.0.initial_stage_pending.load(Ordering::Acquire));

    // Enabling overrides afterwards still triggers background staging of the
    // valid default per-ROM pack!
    control.set_overrides_enabled(true);
    assert!(control.wait_for_boot_staging(Duration::from_secs(5)));
    assert_eq!(control.indexed_override_count(), 1);
    let active = control
        .diagnostics()
        .active_report
        .expect("default pack validated after enable");
    assert_eq!(active.matched.len(), 1);
    assert_eq!((active.matched[0].width, active.matched[0].height), (4, 4));
}

#[test]
fn rejected_commit_does_not_cancel_in_flight_boot_validation() {
    use std::sync::{Arc, Barrier};

    let dir = TempDir::new("reject-keeps-inflight-boot");
    let rom_sha = RomSha256::try_new("6".repeat(64)).unwrap();
    let cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    fs::create_dir_all(&cfg.override_dir).unwrap();

    let hash_a = TextureHash::from_rgba8(2, 2, &[66u8; 16]).unwrap();
    let valid_png = encode_rgba8_png(8, 4, &[77u8; 128]).unwrap();
    fs::write(cfg.override_dir.join(format!("{hash_a}.png")), &valid_png).unwrap();

    let bad_dir = dir.path().join("bad_external_pack");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(bad_dir.join(format!("{hash_a}.png")), b"corrupt png").unwrap();

    let control = TexturePackControl::new();
    // Configure with overrides enabled and wait for initial boot pass, then
    // start a barrier-gated boot validation pass to force the exact in-flight
    // interleaving deterministically.
    assert_eq!(control.configure(cfg.clone()).unwrap(), 1);
    assert!(control.wait_for_boot_staging(Duration::from_secs(5)));

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let entered_w = Arc::clone(&entered);
    let release_w = Arc::clone(&release);
    {
        let _guard = control.0.commit_lock.lock().unwrap();
        // Reset active_report dimensions to 0x0 (metadata-only) to observe the
        // in-flight boot validation completing cleanly afterwards.
        *control.0.active_report.write().unwrap() = None;
        let mut paused = false;
        control.spawn_boot_stage_with_hook_locked(
            cfg.override_dir.clone(),
            Some(cfg.dump_dir.clone()),
            Some(Box::new(move |_| {
                if !paused {
                    paused = true;
                    entered_w.wait();
                    release_w.wait();
                }
            })),
        );
    }

    // Pause boot validation mid-scan, then attempt a rejected malformed commit.
    entered.wait();
    let bad_staged = control.stage_override_dir(&bad_dir, None, false).unwrap();
    assert!(matches!(
        control.commit_staged(bad_staged),
        Err(TexturePackError::ValidationRejected { count: 1, .. })
    ));

    // Release boot validation: it must NOT have been canceled and must populate
    // the validated 8x4 active_report cleanly while keeping the rejected drop's
    // diagnostics intact.
    release.wait();
    assert!(control.wait_for_boot_staging(Duration::from_secs(5)));
    assert_eq!(control.indexed_override_count(), 1);
    let diag = control.diagnostics();
    let active = diag
        .active_report
        .expect("in-flight boot validation completed without cancellation");
    assert_eq!(active.matched.len(), 1);
    assert_eq!((active.matched[0].width, active.matched[0].height), (8, 4));
    assert!(diag.last_rejected_report.is_some());
}

#[test]
fn generation_checked_commit_rejects_stale_generation_cancel_and_pinned_session() {
    use std::sync::{Arc, Barrier};

    let dir = TempDir::new("gen-checked-commit");
    let rom_sha = RomSha256::try_new("7".repeat(64)).unwrap();
    let cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    fs::create_dir_all(&cfg.override_dir).unwrap();

    let hash_a = TextureHash::from_rgba8(2, 1, &[255, 0, 0, 255, 0, 255, 0, 255]).unwrap();
    let png_a = encode_rgba8_png(4, 2, &[0, 0, 255, 255].repeat(8)).unwrap();
    fs::write(cfg.override_dir.join(format!("{hash_a}.png")), &png_a).unwrap();

    let control = TexturePackControl::new();
    assert_eq!(control.configure(cfg.clone()).unwrap(), 1);
    assert!(control.wait_for_boot_staging(Duration::from_secs(5)));
    let start_gen = control.overrides_generation();

    let import_dir = dir.path().join("import_pack");
    fs::create_dir_all(&import_dir).unwrap();
    let png_b = encode_rgba8_png(4, 2, &[255, 255, 0, 255].repeat(8)).unwrap();
    fs::write(import_dir.join(format!("{hash_a}.png")), &png_b).unwrap();

    // 1. Barrier-forced cancellation between stage and swap preserves prior generation.
    let staged_for_cancel = control.stage_override_dir(&import_dir, None, false).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let staged_ready = Arc::new(Barrier::new(2));
    let cancel_applied = Arc::new(Barrier::new(2));
    let c_worker = control.clone();
    let cancel_w = Arc::clone(&cancel);
    let ready_w = Arc::clone(&staged_ready);
    let applied_w = Arc::clone(&cancel_applied);
    let handle = std::thread::spawn(move || {
        ready_w.wait();
        applied_w.wait();
        c_worker.commit_staged_if_generation(staged_for_cancel, start_gen, Some(&cancel_w))
    });
    staged_ready.wait();
    cancel.store(true, Ordering::Release);
    cancel_applied.wait();
    assert!(matches!(
        handle.join().unwrap(),
        Err(TexturePackError::StagingCanceled)
    ));
    assert_eq!(control.overrides_generation(), start_gen);

    // 2. Pinned session refuses hot replacement without mutating active pack.
    control.set_hot_replacement_pinned(true);
    let staged_pinned = control.stage_override_dir(&import_dir, None, false).unwrap();
    assert!(matches!(
        control.commit_staged_if_generation(staged_pinned, start_gen, None),
        Err(TexturePackError::HotReplacementPinned)
    ));
    assert_eq!(control.overrides_generation(), start_gen);
    control.set_hot_replacement_pinned(false);

    // 3. Stale expected generation is refused while preserving active state.
    let staged_stale = control.stage_override_dir(&import_dir, None, false).unwrap();
    assert!(matches!(
        control.commit_staged_if_generation(staged_stale, start_gen.wrapping_sub(1), None),
        Err(TexturePackError::GenerationMismatch { .. })
    ));
    assert_eq!(control.overrides_generation(), start_gen);

    // 4. Matching generation succeeds with exactly one generation bump.
    let staged_ok = control.stage_override_dir(&import_dir, None, false).unwrap();
    let report = control
        .commit_staged_if_generation(staged_ok, start_gen, None)
        .expect("matching generation commits");
    assert_eq!(report.matched.len(), 1);
    assert_eq!(control.overrides_generation(), start_gen + 1);
}

#[test]
fn verified_reads_reject_post_stage_file_tampering() {
    let dir = TempDir::new("sha-pinned-read");
    let rom_sha = RomSha256::try_new("8".repeat(64)).unwrap();
    let cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    fs::create_dir_all(&cfg.override_dir).unwrap();

    let hash_a = TextureHash::from_rgba8(2, 1, &[255, 0, 0, 255, 0, 255, 0, 255]).unwrap();
    let png_path = cfg.override_dir.join(format!("{hash_a}.png"));
    let png_orig = encode_rgba8_png(4, 2, &[0, 0, 255, 255].repeat(8)).unwrap();
    fs::write(&png_path, &png_orig).unwrap();

    let control = TexturePackControl::new();
    let staged = control
        .stage_override_dir(&cfg.override_dir, None, false)
        .unwrap();
    assert!(staged.report().matched[0].file_sha256.is_some());
    control.commit_staged(staged).unwrap();

    // Good read succeeds while file matches staged SHA-256.
    let loaded = control.load_override(&hash_a).unwrap().unwrap();
    assert_eq!((loaded.width(), loaded.height()), (4, 2));

    // Tamper with the PNG on disk after staging: lazy read must reject digest drift.
    let png_tampered = encode_rgba8_png(4, 2, &[255, 0, 0, 255].repeat(8)).unwrap();
    fs::write(&png_path, &png_tampered).unwrap();
    let err = control
        .load_override(&hash_a)
        .unwrap()
        .expect_err("tampered file must fail SHA-pinned read");
    assert!(matches!(
        err,
        TexturePackError::OverrideDigestMismatch { .. }
    ));
}

#[test]
fn observation_capture_records_tmem_offset_invariance_ci4_tlut_variants_and_rt64_v5() {
    let dir = TempDir::new("obs-capture");
    let rom_sha = RomSha256::try_new("9".repeat(64)).unwrap();
    let mut cfg = TexturePackConfig::for_rom(dir.path(), &rom_sha);
    cfg.dump_enabled = true;

    let control = TexturePackControl::new();
    control.configure(cfg).unwrap();

    // 4x1 RGBA16 tile (8 bytes = 1 TMEM word) placed at two different TMEM offsets (word 0 and word 8).
    let rgba16_row: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
    let mut proj_a = TmemGpuProjection {
        bytes: [0u8; 4096],
        validity_words: [0u32; 128],
    };
    let mut proj_b = proj_a;
    for (i, &b) in rgba16_row.iter().enumerate() {
        proj_a.bytes[i] = b;
        proj_a.validity_words[i >> 5] |= 1 << (i & 31);
        let off_b = 64 + i;
        proj_b.bytes[off_b] = b;
        proj_b.validity_words[off_b >> 5] |= 1 << (off_b & 31);
    }
    let tile_a = TileBindingParams {
        tmem_word_address: 0,
        line_words: 1,
        mask_s: 0,
        shift_s: 0,
        mode_s_mirror: 0,
        mode_s_clamp: 1,
        mask_t: 0,
        shift_t: 0,
        mode_t_mirror: 0,
        mode_t_clamp: 1,
        low_s: 0,
        low_t: 0,
        high_s: 3 << 2,
        high_t: 0,
        bound: 1,
        format: 0,
        pixel_size: 2,
        palette: 0,
        lut_mode: 0,
        reserved_zero: 0,
    };
    let mut tile_b = tile_a;
    tile_b.tmem_word_address = 8;

    let expected_v5 = compute_admitted_rt64_v5_hash(&proj_a, tile_a).unwrap();
    let expected_v5_b = compute_admitted_rt64_v5_hash(&proj_b, tile_b).unwrap();
    assert_eq!(expected_v5.hash, expected_v5_b.hash);

    control.record_observed_tmem_tile(&proj_a, tile_a);
    let rev1 = control.tile_observation_revision();
    // Same decoded tile at a different TMEM offset deduplicates cleanly.
    control.record_observed_tmem_tile(&proj_b, tile_b);
    assert_eq!(control.tile_observation_revision(), rev1);

    let snap = control.tile_observations_snapshot();
    assert!(snap.is_valid_for_automatic_matching(&rom_sha));
    let matches = snap
        .lookup_foreign(
            &rom_sha,
            ForeignHashAlgorithm::Rt64,
            RT64_V5_HASH_VERSION,
            &expected_v5.to_hex(),
        )
        .expect("RT64 v5 observation recorded");
    assert_eq!(matches.len(), 1);
    let obs = matches.iter().next().unwrap();
    assert_eq!((obs.width, obs.height), (4, 1));
    assert!(snap.lookup_observed_key(&rom_sha, obs.key).is_some());
}

#[test]
fn verified_immutable_and_digest_pinned_pack_entries_reject_mutation_on_lazy_load() {
    let dir = TempDir::new("verified-immutable-pack");
    let hash = TextureHash::from_rgba8(2, 2, &[255, 0, 0, 255].repeat(4)).unwrap();
    let png_bytes = encode_rgba8_png(2, 2, &[0, 255, 0, 255].repeat(4)).unwrap();
    let png_sha: [u8; 32] = Sha256::digest(&png_bytes).into();

    // 1. ImmutableBytes loads without touching disk even if path does not exist.
    let missing_path = dir.path().join("never-written.png");
    let staged_imm = StagedTexturePack::from_verified_entries(
        dir.path().to_path_buf(),
        vec![VerifiedTexturePackEntry {
            hash,
            file_name: format!("{hash}.png"),
            path: missing_path,
            format: TextureOverrideFormat::Png,
            width: 2,
            height: 2,
            mip_levels: 2,
            source: TextureOverrideSource::ImmutableBytes {
                bytes: Arc::from(png_bytes.as_slice()),
                sha256: png_sha,
            },
        }],
    )
    .expect("stage immutable");
    let control = TexturePackControl::new();
    control.commit_staged(staged_imm).expect("commit immutable");
    assert_eq!(control.indexed_override_count(), 1);
    assert!(matches!(
        control.poll_or_request_override(&hash),
        OverrideLoadStatus::Pending | OverrideLoadStatus::Ready(_)
    ));
    assert!(control.wait_for_pending_overrides(Duration::from_secs(5)));
    assert!(matches!(
        control.poll_or_request_override(&hash),
        OverrideLoadStatus::Ready(img) if img.width() == 2 && img.height() == 2
    ));

    // 2. VerifiedFile succeeds while intact, and fails loudly if mutated on disk.
    let cached_path = dir.path().join(format!("{hash}.png"));
    fs::write(&cached_path, &png_bytes).unwrap();
    let staged_file = StagedTexturePack::from_verified_entries(
        dir.path().to_path_buf(),
        vec![VerifiedTexturePackEntry {
            hash,
            file_name: format!("{hash}.png"),
            path: cached_path.clone(),
            format: TextureOverrideFormat::Png,
            width: 2,
            height: 2,
            mip_levels: 2,
            source: TextureOverrideSource::VerifiedFile {
                path: cached_path.clone(),
                expected_len: png_bytes.len() as u64,
                expected_sha256: png_sha,
            },
        }],
    )
    .expect("stage verified file");
    // Corrupt cached file before async loader reads it.
    let mut corrupted = png_bytes.clone();
    corrupted[0] ^= 0xFF;
    fs::write(&cached_path, &corrupted).unwrap();
    control.commit_staged(staged_file).expect("commit verified file");
    let _ = control.poll_or_request_override(&hash);
    assert!(control.wait_for_pending_overrides(Duration::from_secs(5)));
    assert!(matches!(
        control.poll_or_request_override(&hash),
        OverrideLoadStatus::Failed(msg) if msg.contains("digest or size mismatch")
    ));
}

#[test]
fn workshop_watch_preserves_live_pixels_and_generation_on_failed_saves() {
    let dir = TempDir::new("watch");
    let rom = RomSha256::try_new("a".repeat(64)).unwrap();
    let cfg = TexturePackConfig::for_rom(dir.path(), &rom);
    let root = cfg.override_dir.clone();
    fs::create_dir(&root).unwrap();
    let pack = TexturePackControl::new();
    pack.configure(cfg).unwrap();
    let mut watcher = TexturePackWatcher::new(root.clone());
    assert!(!watcher.poll(&pack).unwrap());
    let first = TextureHash::from_rgba8(1, 1, &[0; 4]).unwrap();
    let second = TextureHash::from_rgba8(1, 1, &[1; 4]).unwrap();
    let file = root.join(format!("{first}.png"));
    let other = root.join(format!("{second}.png"));
    let ready = |hash| match pack.poll_or_request_override(&hash) {
        OverrideLoadStatus::Ready(image) => image,
        other => panic!("expected immediately ready pixels, got {other:?}"),
    };
    let png1 = encode_rgba8_png(1, 1, &[1; 4]).unwrap();
    let png2 = encode_rgba8_png(1, 1, &[2; 4]).unwrap();
    fs::write(&file, &png1).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(100))
        .unwrap();
    assert!(watcher.poll(&pack).unwrap());
    let gen1 = pack.overrides_generation();
    let old = ready(first);
    assert_eq!(old.mip_levels()[0], [1; 4]);
    assert!(!watcher.poll(&pack).unwrap());

    fs::write(&file, &png2).unwrap();
    assert!(watcher.poll(&pack).unwrap());
    assert_eq!(old.mip_levels()[0], [1; 4]);
    let gen2 = pack.overrides_generation();
    assert_eq!(gen2, gen1 + 1);
    assert_eq!(ready(first).mip_levels()[0], [2; 4]);
    let active = pack.diagnostics().active_report;
    fs::write(&other, &png1).unwrap();
    let mut corrupt = png2.clone();
    corrupt[30] ^= 1;
    for bad in [
        &[][..],
        &png2[..png2.len() - 1],
        &corrupt,
        &[&png2[..], b"x"].concat(),
    ] {
        fs::write(&file, bad).unwrap();
        let warning = watcher.poll(&pack).unwrap_err().to_string();
        assert!(warning.contains(&first.to_hex()), "{warning}");
        assert!(!watcher.poll(&pack).unwrap());
        assert_eq!(pack.overrides_generation(), gen2);
        assert_eq!(pack.diagnostics().active_report, active);
        assert!(!pack.contains_override(&second));
        assert_eq!(ready(first).mip_levels()[0], [2; 4]);
        assert_eq!(pack.load_override(&first).unwrap().unwrap(), ready(first));
    }
    fs::File::create(&file)
        .unwrap()
        .set_len(MAX_OVERRIDE_FILE_BYTES + 1)
        .unwrap();
    assert!(watcher.poll(&pack).is_err());
    fs::remove_file(&file).unwrap();
    assert!(watcher.poll(&pack).is_err());
    assert_eq!(pack.overrides_generation(), gen2);
    assert_eq!(ready(first).mip_levels()[0], [2; 4]);
    fs::write(&file, png2).unwrap();
    pack.set_hot_replacement_pinned(true);
    assert!(matches!(
        watcher.poll(&pack),
        Err(TexturePackError::HotReplacementPinned)
    ));
    assert_eq!(pack.overrides_generation(), gen2);
    pack.set_hot_replacement_pinned(false);
    assert!(watcher.poll(&pack).unwrap());
    assert_eq!(ready(second).mip_levels()[0], [1; 4]);
    assert_eq!(pack.loaded_override_count(), 2);
}

#[test]
fn workshop_rt64_tlut_and_unadmitted_geometry() {
    let dir = TempDir::new("rt64");
    let root = dir.path().canonicalize().unwrap();
    let pack = TexturePackControl::new();
    let rom = RomSha256::try_new("9".repeat(64)).unwrap();
    pack.configure(TexturePackConfig::for_rom(&root, &rom))
        .unwrap();
    let mut tmem = empty_tmem();
    write_tmem_byte(&mut tmem, 0, 0);
    write_tmem_tlut_entry(&mut tmem, 0, 0xf801);
    let ci4 = make_tile_binding(0, 1, 2, 1, 2, 0, 0, TLUT_MODE_RGBA16);
    let ci8 = make_tile_binding(0, 1, 1, 1, 2, 1, 0, TLUT_MODE_RGBA16);
    assert_eq!(
        pack.enqueue_raw_tile_for_dump(&tmem, ci4),
        DumpEnqueueStatus::Closed
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    pack.set_rt64_dump_dir(root.clone()).unwrap();
    for tile in [
        ci4,
        ci8,
        TileBindingParams {
            low_s: 3,
            high_s: 4,
            ..ci4
        },
    ] {
        assert_eq!(
            pack.enqueue_raw_tile_for_dump(&tmem, tile),
            DumpEnqueueStatus::Queued
        );
    }
    assert!(pack.flush_dumps(Duration::from_secs(5)));
    let json = fs::read_to_string(root.join("rt64-associations.json")).unwrap();
    let tlut = xxhash_rust::xxh3::xxh3_64(&[0xf8, 1].repeat(4));
    assert_eq!(
        json.matches(&format!(r#""tlut_hash":"{tlut:016x}""#))
            .count(),
        2
    );
    assert_eq!(json.matches(r#""rt64_v5":null"#).count(), 1);
    assert_eq!(json.matches(r#""unresolved":true"#).count(), 1);
    assert_eq!(pack.stats().dumped_count, 2);
    assert_eq!(fs::read_dir(root).unwrap().count(), 3);
}

#[cfg(unix)]
#[test]
fn workshop_dump_rejects_traversal_symlinks_and_redirects() {
    use std::os::unix::fs::symlink;
    let dir = TempDir::new("containment");
    let root = dir.path().canonicalize().unwrap();
    let pack = TexturePackControl::new();
    let output = root.join("output");
    let outside = root.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &output).unwrap();
    assert!(pack.set_rt64_dump_dir(output.join("nested")).is_err());
    assert!(pack.set_rt64_dump_dir(root.join("../escape")).is_err());
    fs::remove_file(&output).unwrap();
    fs::create_dir(&output).unwrap();
    let manifest = output.join("rt64-associations.json");
    symlink(outside.join("manifest"), &manifest).unwrap();
    assert!(pack.set_rt64_dump_dir(output.clone()).is_err());
    fs::remove_file(manifest).unwrap();
    pack.set_rt64_dump_dir(output.clone()).unwrap();
    let mut tmem = empty_tmem();
    write_tmem_byte(&mut tmem, 0, 0xff);
    let tile = make_tile_binding(0, 1, 1, 1, 4, 1, 0, 0);
    let id = compute_admitted_rt64_v5_hash(&tmem, tile).unwrap().to_hex();
    symlink(outside.join("victim"), output.join(format!("{id}.png"))).unwrap();
    pack.enqueue_raw_tile_for_dump(&tmem, tile);
    assert!(pack.flush_dumps(Duration::from_secs(5)));
    assert_eq!(pack.stats().error_count, 1);
    fs::rename(&output, root.join("retired")).unwrap();
    symlink(&outside, &output).unwrap();
    tmem.bytes[0] = 0;
    pack.enqueue_raw_tile_for_dump(&tmem, tile);
    assert!(pack.flush_dumps(Duration::from_secs(5)));
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn workshop_dump_allows_os_temp_prefix_symlinks_and_rejects_user_symlinks_and_traversal() {
    use std::os::unix::fs::symlink;

    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let unique = |tag: &str| {
        format!(
            "fn64-dump-prefix-{tag}-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    };

    // (a) Paths under std::env::temp_dir() (/var/folders/... on macOS) and
    // /tmp/<unique> (/tmp -> /private/tmp on macOS) must work cleanly.
    let env_dir = CleanupDir(std::env::temp_dir().join(unique("env-temp")));
    let pack = TexturePackControl::new();
    pack.set_rt64_dump_dir(env_dir.0.clone()).unwrap();
    let mut tmem = empty_tmem();
    write_tmem_byte(&mut tmem, 0, 0x55);
    let tile = make_tile_binding(0, 1, 1, 1, 4, 1, 0, 0);
    pack.enqueue_raw_tile_for_dump(&tmem, tile);
    assert!(pack.flush_dumps(Duration::from_secs(5)));
    assert!(env_dir.0.join("rt64-associations.json").is_file());

    let tmp_dir = CleanupDir(Path::new("/tmp").join(unique("slash-tmp")));
    let pack2 = TexturePackControl::new();
    pack2.set_rt64_dump_dir(tmp_dir.0.clone()).unwrap();
    pack2.enqueue_raw_tile_for_dump(&tmem, tile);
    assert!(pack2.flush_dumps(Duration::from_secs(5)));
    assert!(tmp_dir.0.join("rt64-associations.json").is_file());

    // Final dump target itself being a symlink (including /tmp on macOS) is
    // strictly rejected.
    #[cfg(target_os = "macos")]
    {
        let pack_root = TexturePackControl::new();
        assert!(pack_root.set_rt64_dump_dir(PathBuf::from("/tmp")).is_err());
        assert!(pack_root.set_rt64_dump_dir(PathBuf::from("/tmp/.")).is_err());
    }

    // (b) User-created symlinked leaf directory and symlinked intermediate
    // subdirectory under /tmp/<unique> are strictly rejected.
    let outside = CleanupDir(Path::new("/tmp").join(unique("outside")));
    fs::create_dir_all(&outside.0).unwrap();
    let leaf_link = tmp_dir.0.join("leaf-link");
    symlink(&outside.0, &leaf_link).unwrap();
    let pack3 = TexturePackControl::new();
    assert!(pack3.set_rt64_dump_dir(leaf_link.clone()).is_err());
    assert!(pack3.set_rt64_dump_dir(leaf_link.join("nested")).is_err());

    // (c) Parent traversal (..) is strictly rejected.
    assert!(pack3.set_rt64_dump_dir(tmp_dir.0.join("../escape")).is_err());
    assert!(pack3
        .set_rt64_dump_dir(env_dir.0.join("../escape"))
        .is_err());
}

#[test]
fn workshop_worker_publishes_and_wakes_presentation_without_lazy_reads() {
    let dir = TempDir::new("watch-worker");
    let rom = RomSha256::try_new("c".repeat(64)).unwrap();
    let cfg = TexturePackConfig::for_rom(dir.path(), &rom);
    fs::create_dir(&cfg.override_dir).unwrap();
    let hash = TextureHash::from_rgba8(1, 1, &[0; 4]).unwrap();
    let path = cfg.override_dir.join(format!("{hash}.png"));
    fs::write(&path, encode_rgba8_png(1, 1, &[1; 4]).unwrap()).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(100))
        .unwrap();
    let pack = TexturePackControl::new();
    let (tx, rx) = mpsc::channel();
    pack.set_on_override_ready(move || {
        let _ = tx.send(std::thread::current().id());
    });
    assert_eq!(pack.configure_watched(cfg).unwrap(), 0);
    for expected in [1, 2] {
        assert_ne!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            std::thread::current().id()
        );
        assert!(
            matches!(pack.poll_or_request_override(&hash), OverrideLoadStatus::Ready(image)
            if image.mip_levels()[0] == vec![expected; 4 * expected as usize])
        );
        if expected == 1 {
            fs::write(&path, encode_rgba8_png(2, 1, &[2; 8]).unwrap()).unwrap();
        }
    }
}

fn build_synthetic_dds_dx10(
    width: u32,
    height: u32,
    dxgi_format: u32,
    mip_count: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(148 + payload.len());
    out.extend_from_slice(b"DDS ");
    let mut header = [0u8; 124];
    header[0..4].copy_from_slice(&124u32.to_le_bytes());
    header[4..8].copy_from_slice(&0x0002_100Fu32.to_le_bytes());
    header[8..12].copy_from_slice(&height.to_le_bytes());
    header[12..16].copy_from_slice(&width.to_le_bytes());
    header[24..28].copy_from_slice(&mip_count.to_le_bytes());
    header[72..76].copy_from_slice(&32u32.to_le_bytes());
    header[76..80].copy_from_slice(&0x4u32.to_le_bytes()); // DDPF_FOURCC
    header[80..84].copy_from_slice(b"DX10");
    header[104..108].copy_from_slice(&0x1000u32.to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(&dxgi_format.to_le_bytes());
    out.extend_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn build_synthetic_dds_fourcc(
    width: u32,
    height: u32,
    fourcc: &[u8; 4],
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(128 + payload.len());
    out.extend_from_slice(b"DDS ");
    let mut header = [0u8; 124];
    header[0..4].copy_from_slice(&124u32.to_le_bytes());
    header[4..8].copy_from_slice(&0x0000_1007u32.to_le_bytes());
    header[8..12].copy_from_slice(&height.to_le_bytes());
    header[12..16].copy_from_slice(&width.to_le_bytes());
    header[24..28].copy_from_slice(&1u32.to_le_bytes());
    header[72..76].copy_from_slice(&32u32.to_le_bytes());
    header[76..80].copy_from_slice(&0x4u32.to_le_bytes());
    header[80..84].copy_from_slice(fourcc);
    header[104..108].copy_from_slice(&0x1000u32.to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(payload);
    out
}

#[test]
fn rice_filename_parser_and_rgb_alpha_merger() {
    let p_all = parse_rice_texture_filename("SYNTHPACK#A1B2C3D4#0#2_all.png").unwrap();
    assert_eq!(p_all.internal_name, "SYNTHPACK");
    assert_eq!(p_all.key.tex_crc, 0xA1B2_C3D4);
    assert_eq!(p_all.key.fmt, 0);
    assert_eq!(p_all.key.siz, 2);
    assert_eq!(p_all.key.pal_crc, None);
    assert_eq!(p_all.variant, RiceImageVariant::All);
    assert_eq!(p_all.format, TextureOverrideFormat::Png);

    let p_ci = parse_rice_texture_filename("SYNTHPACK#01020304#2#0#DEADBEEF_ciByRGBA.png").unwrap();
    assert_eq!(p_ci.key.pal_crc, Some(0xDEAD_BEEF));
    assert_eq!(p_ci.variant, RiceImageVariant::CiByRgba);

    let p_bare = parse_rice_texture_filename("SYNTHPACK#11223344#3#1.dds").unwrap();
    assert_eq!(p_bare.variant, RiceImageVariant::Bare);
    assert_eq!(p_bare.format, TextureOverrideFormat::Dds);

    let p_rgb = parse_rice_texture_filename("SYNTHPACK#55667788#0#2_rgb.png").unwrap();
    let p_a = parse_rice_texture_filename("SYNTHPACK#55667788#0#2_a.png").unwrap();
    assert_eq!(p_rgb.key, p_a.key);
    assert_eq!(p_rgb.variant, RiceImageVariant::Rgb);
    assert_eq!(p_a.variant, RiceImageVariant::Alpha);

    assert!(parse_rice_texture_filename("not_rice.png").is_none());
    assert!(parse_rice_texture_filename("#11223344#0#2_all.png").is_none());

    // Merge _rgb + _a into exact RGBA8.
    let rgb = DecodedTexture::try_new(2, 1, vec![200, 100, 50, 255, 10, 20, 30, 255]).unwrap();
    let alpha = DecodedTexture::try_new(2, 1, vec![128, 128, 128, 255, 0, 0, 0, 255]).unwrap();
    let merged = merge_rice_rgb_and_alpha(rgb, alpha).unwrap();
    assert_eq!(merged.rgba8(), &[200, 100, 50, 128, 10, 20, 30, 0]);

    // Mismatched dimensions fail cleanly with typed error.
    let bad_alpha = DecodedTexture::try_new(1, 1, vec![255, 255, 255, 255]).unwrap();
    let rgb2 = DecodedTexture::try_new(2, 1, vec![200, 100, 50, 255, 10, 20, 30, 255]).unwrap();
    assert!(matches!(
        merge_rice_rgb_and_alpha(rgb2, bad_alpha),
        Err(TexturePackError::RiceCodec(_))
    ));
}

#[test]
fn rt64_autopath_rice_folder_zstd_archive_and_security_negatives() {
    let dir = TempDir::new("community-rt64");
    let rt64_root = dir.path().join("synth_rt64_pack");
    fs::create_dir_all(rt64_root.join("hud/icons")).unwrap();
    fs::create_dir_all(rt64_root.join("world/walls")).unwrap();

    let h_all = 0x0123_4567_89ab_cdefu64;
    let h_pair = 0xfedc_ba98_7654_3210u64;
    let h_ci_fallback = 0x1111_2222_3333_4444u64;
    let h_png_to_dds = 0x5555_6666_7777_8888u64;

    let png_all = encode_rgba8_png(4, 4, &[240, 30, 90, 255].repeat(16)).unwrap();
    let png_rgb = encode_rgba8_png(4, 4, &[20, 200, 240, 255].repeat(16)).unwrap();
    let png_a = encode_rgba8_png(4, 4, &[120, 120, 120, 255].repeat(16)).unwrap();
    let png_ci = encode_rgba8_png(4, 4, &[50, 250, 50, 255].repeat(16)).unwrap();
    let dds_shipped = encode_dds_rgba8(4, 4, &[&[180, 90, 255, 255].repeat(16)]).unwrap();

    let rt64_json = format!(
        r#"{{
            "configuration": {{"configurationVersion": 3, "hashVersion": 5, "autoPath": "rice"}},
            "textures": [
                {{"hashes": {{"rt64": "{h_all:016x}", "rice": "12345678#0#2"}}, "path": ""}},
                {{"hashes": {{"rt64": "{h_pair:016x}", "rice": "89abcdef#2#0#cafebabe"}}, "path": ""}},
                {{"hashes": {{"rt64": "{h_ci_fallback:016x}", "rice": "01020304#2#1#deadbeef"}}, "path": ""}},
                {{"hashes": {{"rt64": "{h_png_to_dds:016x}"}}, "path": "world/walls/banner.png"}}
            ]
        }}"#
    );

    fs::write(rt64_root.join("rt64.json"), rt64_json.as_bytes()).unwrap();
    fs::write(
        rt64_root.join("hud/icons/SYNTH#12345678#0#2_all.png"),
        &png_all,
    )
    .unwrap();
    fs::write(
        rt64_root.join("world/walls/SYNTH#89ABCDEF#2#0#CAFEBABE_rgb.png"),
        &png_rgb,
    )
    .unwrap();
    fs::write(
        rt64_root.join("world/walls/SYNTH#89ABCDEF#2#0#CAFEBABE_a.png"),
        &png_a,
    )
    .unwrap();
    fs::write(
        rt64_root.join("SYNTH#01020304#2#1_ciByRGBA.png"),
        &png_ci,
    )
    .unwrap();
    fs::write(rt64_root.join("world/walls/banner.dds"), &dds_shipped).unwrap();

    // 1. Loose RT64 folder resolves empty-path `autoPath: "rice"` joins, paired `_rgb`+`_a`,
    // palette-less `_ciByRGBA` fallback, and `.png` -> `.dds` shipped-asset resolution.
    let control = TexturePackControl::new();
    let staged = control
        .stage_override_dir(&rt64_root, None, false)
        .expect("stage RT64 folder");
    assert_eq!(staged.report().pack_format, TexturePackFormat::Rt64Folder);
    assert_eq!(staged.report().matched.len(), 4);
    assert!(!staged.has_blocking_errors());
    control.commit_staged(staged).unwrap();
    assert!(control.has_rt64_overrides());

    let dummy_native = TextureHash::from_rgba8(1, 1, &[0, 0, 0, 255]).unwrap();
    // `resolve_tile_override_key` must NOT enqueue any background decode job.
    assert_eq!(
        control.resolve_tile_override_key(dummy_native, Some(h_pair)),
        Some(OverrideLookupKey::Rt64(h_pair))
    );
    assert_eq!(control.loader_decode_count(), 0);

    // Trigger lazy decode for paired `_rgb` + `_a` and `.png` -> `.dds`.
    let (lk, st) = control.poll_or_request_tile_override(dummy_native, Some(h_pair));
    assert_eq!(lk, OverrideLookupKey::Rt64(h_pair));
    assert!(matches!(st, OverrideLoadStatus::Pending));
    let _ = control.poll_or_request_tile_override(dummy_native, Some(h_png_to_dds));
    let _ = control.poll_or_request_tile_override(dummy_native, Some(h_ci_fallback));
    assert!(control.wait_for_pending_overrides(Duration::from_secs(5)));
    assert_eq!(control.loader_decode_count(), 3);

    match control.poll_or_request_lookup(OverrideLookupKey::Rt64(h_pair)) {
        OverrideLoadStatus::Ready(img) => {
            assert_eq!(&img.mip_levels()[0][0..4], &[20, 200, 240, 120]);
        }
        other => panic!("expected Ready merged _rgb+_a via RT64 autoPath, got {other:?}"),
    }
    match control.poll_or_request_lookup(OverrideLookupKey::Rt64(h_png_to_dds)) {
        OverrideLoadStatus::Ready(img) => {
            assert_eq!(&img.mip_levels()[0][0..4], &[180, 90, 255, 255]);
        }
        other => panic!("expected Ready .dds resolved from .png path, got {other:?}"),
    }
    match control.poll_or_request_lookup(OverrideLookupKey::Rt64(h_ci_fallback)) {
        OverrideLoadStatus::Ready(img) => {
            assert_eq!(&img.mip_levels()[0][0..4], &[50, 250, 50, 255]);
        }
        other => panic!("expected Ready _ciByRGBA fallback, got {other:?}"),
    }

    // 2. Zstd (method 93) + Deflate (method 8) + Stored (method 0) RT64 `.rtz` archive!
    let rtz_bytes = zip_pack::build_synthetic_zip_with_methods(&[
        ("__MACOSX/._SYNTH.png", b"junk", 0),
        ("rt64.json", rt64_json.as_bytes(), 93),
        ("hud/icons/SYNTH#12345678#0#2_all.png", &png_all, 93),
        ("world/walls/SYNTH#89ABCDEF#2#0#CAFEBABE_rgb.png", &png_rgb, 93),
        ("world/walls/SYNTH#89ABCDEF#2#0#CAFEBABE_a.png", &png_a, 8),
        ("SYNTH#01020304#2#1_ciByRGBA.png", &png_ci, 0),
        ("world/walls/banner.dds", &dds_shipped, 93),
    ]);
    let rtz_path = dir.path().join("synth_zstd.rtz");
    fs::write(&rtz_path, &rtz_bytes).unwrap();
    assert!(looks_like_texture_pack_zip(&rtz_path));

    let staged_rtz = control
        .stage_override_dir(&rtz_path, None, false)
        .expect("stage Zstd .rtz");
    assert_eq!(staged_rtz.report().pack_format, TexturePackFormat::Rt64Rtz);
    assert_eq!(staged_rtz.report().matched.len(), 4);
    control.commit_staged(staged_rtz).unwrap();

    let _ = control.poll_or_request_lookup(OverrideLookupKey::Rt64(h_all));
    let _ = control.poll_or_request_lookup(OverrideLookupKey::Rt64(h_png_to_dds));
    assert!(control.wait_for_pending_overrides(Duration::from_secs(5)));
    match control.poll_or_request_lookup(OverrideLookupKey::Rt64(h_all)) {
        OverrideLoadStatus::Ready(img) => {
            assert_eq!(&img.mip_levels()[0][0..4], &[240, 30, 90, 255]);
        }
        other => panic!("expected Ready from Zstd .rtz, got {other:?}"),
    }
    match control.poll_or_request_lookup(OverrideLookupKey::Rt64(h_png_to_dds)) {
        OverrideLoadStatus::Ready(img) => {
            assert_eq!(&img.mip_levels()[0][0..4], &[180, 90, 255, 255]);
        }
        other => panic!("expected Ready Zstd DDS from .rtz, got {other:?}"),
    }

    // 3. Standalone Rice `.zip` WITHOUT `rt64.json` indexes 0 overrides (clean-room policy).
    let rice_only_zip = zip_pack::build_synthetic_zip(&[(
        "SYNTH#12345678#0#2_all.png",
        &png_all,
        false,
    )]);
    let rice_only_path = dir.path().join("rice_only_no_json.zip");
    fs::write(&rice_only_path, &rice_only_zip).unwrap();
    let staged_rice_only = control
        .stage_override_dir(&rice_only_path, None, false)
        .unwrap();
    assert_eq!(staged_rice_only.matched_count(), 0);

    // 4. Negative security tests: zip-slip traversal, absolute path, drive prefix, oversize dims.
    for evil_name in [
        "../escape.png",
        "sub/../../escape.png",
        "/etc/passwd.png",
        "C:\\windows\\system32\\evil.png",
    ] {
        let evil_zip = zip_pack::build_synthetic_zip(&[(evil_name, &png_all, false)]);
        let evil_path = dir.path().join("evil.zip");
        fs::write(&evil_path, &evil_zip).unwrap();
        assert!(
            matches!(
                control.stage_override_dir(&evil_path, None, false),
                Err(TexturePackError::ZipArchive(_))
            ),
            "zip-slip path {evil_name:?} must be rejected"
        );
    }

    let oversize_png = make_raw_png(MAX_OVERRIDE_TEXTURE_DIM + 1, 4, 8, 6, 0, None, None, &[0]);
    let oversize_zip = zip_pack::build_synthetic_zip(&[(
        "0123456789abcdef.png",
        &oversize_png,
        false,
    )]);
    let oversize_path = dir.path().join("oversize.zip");
    fs::write(&oversize_path, &oversize_zip).unwrap();
    let staged_over = control.stage_override_dir(&oversize_path, None, false).unwrap();
    assert!(staged_over.has_blocking_errors());
    assert!(matches!(
        control.commit_staged(staged_over),
        Err(TexturePackError::ValidationRejected { .. })
    ));

    // Tight entry count / byte caps reject cleanly.
    let small_limits = ZipPackLimits {
        max_entries: 1,
        ..Default::default()
    };
    assert!(matches!(
        ZipPackArchive::open(&rtz_path, small_limits),
        Err(TexturePackError::ZipArchive(_))
    ));
}

#[test]
fn dds_codec_decodes_rgba8_bgra8_bc1_bc2_bc3_bc7_and_rejects_unsupported_dxgi() {
    // 1. Uncompressed DX10 RGBA8 with 2 mip levels.
    let mip0 = [10u8, 20, 30, 255].repeat(4 * 4);
    let mip1 = [40u8, 50, 60, 255].repeat(2 * 2);
    let dds_rgba = encode_dds_rgba8(4, 4, &[&mip0, &mip1]).unwrap();
    let decoded = decode_dds(&dds_rgba).unwrap();
    assert_eq!(decoded.width(), 4);
    assert_eq!(decoded.height(), 4);
    assert_eq!(decoded.mip_level_count(), 2);
    assert_eq!(&decoded.mip_levels()[0][0..4], &[10, 20, 30, 255]);
    assert_eq!(&decoded.mip_levels()[1][0..4], &[40, 50, 60, 255]);

    // 2. Uncompressed DX10 BGRA8 (single mip -> auto mipmap chain).
    let bgra = [30u8, 20, 10, 200].repeat(4 * 4);
    let dds_bgra = build_synthetic_dds_dx10(4, 4, DXGI_FORMAT_B8G8R8A8_UNORM, 1, &bgra);
    let dec_bgra = decode_dds(&dds_bgra).unwrap();
    assert_eq!(dec_bgra.mip_level_count(), 3);
    assert_eq!(&dec_bgra.mip_levels()[0][0..4], &[10, 20, 30, 200]);

    // 3. BC1 / DXT1 opaque (c0 = pure red 0xF800 > c1 = pure blue 0x001F, all index 0).
    let mut bc1 = [0u8; 8];
    bc1[0..2].copy_from_slice(&0xF800u16.to_le_bytes());
    bc1[2..4].copy_from_slice(&0x001Fu16.to_le_bytes());
    bc1[4..8].copy_from_slice(&0x0000_0000u32.to_le_bytes());
    let dds_bc1 = build_synthetic_dds_fourcc(4, 4, b"DXT1", &bc1);
    let dec_bc1 = decode_dds(&dds_bc1).unwrap();
    assert_eq!(&dec_bc1.mip_levels()[0][0..4], &[255, 0, 0, 255]);

    // BC1 punch-through transparent (c0 <= c1, index 3 -> [0,0,0,0]).
    let mut bc1_alpha = [0u8; 8];
    bc1_alpha[0..2].copy_from_slice(&0x001Fu16.to_le_bytes());
    bc1_alpha[2..4].copy_from_slice(&0xF800u16.to_le_bytes());
    bc1_alpha[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    let dec_bc1_a = decode_dds(&build_synthetic_dds_fourcc(4, 4, b"DXT1", &bc1_alpha)).unwrap();
    assert_eq!(&dec_bc1_a.mip_levels()[0][0..4], &[0, 0, 0, 0]);

    // 4. BC2 / DXT3 (4-bit explicit alpha = 0x8 -> 0x88, pure green c0 = 0x07E0).
    let mut bc2 = [0u8; 16];
    bc2[0..8].fill(0x88);
    bc2[8..10].copy_from_slice(&0x07E0u16.to_le_bytes());
    bc2[10..12].copy_from_slice(&0x0000u16.to_le_bytes());
    let dec_bc2 = decode_dds(&build_synthetic_dds_fourcc(4, 4, b"DXT3", &bc2)).unwrap();
    assert_eq!(&dec_bc2.mip_levels()[0][0..4], &[0, 255, 0, 0x88]);

    // 5. BC3 / DXT5 (a0 = 200, a1 = 100, index 0 -> 200; color c0 = pure blue 0x001F).
    let mut bc3 = [0u8; 16];
    bc3[0] = 200;
    bc3[1] = 100;
    bc3[8..10].copy_from_slice(&0x001Fu16.to_le_bytes());
    bc3[10..12].copy_from_slice(&0x0000u16.to_le_bytes());
    let dec_bc3 = decode_dds(&build_synthetic_dds_fourcc(4, 4, b"DXT5", &bc3)).unwrap();
    assert_eq!(&dec_bc3.mip_levels()[0][0..4], &[0, 0, 255, 200]);

    // 6. BC7 Mode 6 (1 subset, 7-bit RGBA + 1 p-bit = exact 8-bit endpoints, all index 0).
    // Build exact Mode 6 block for RGBA = (0xA0, 0x60, 0xE0, 0xC0) with p0=0, p1=0.
    let mut bits: u128 = 1u128 << 6; // mode 6: 0b0100_0000
    let mut pos = 7u32;
    let push = |bits: &mut u128, pos: &mut u32, val: u32, count: u32| {
        *bits |= u128::from(val & ((1u32 << count) - 1)) << *pos;
        *pos += count;
    };
    // R0, R1, G0, G1, B0, B1, A0, A1 (7 bits each; shifted left by 1 with p-bit 0).
    for v in [0x50, 0x50, 0x30, 0x30, 0x70, 0x70, 0x60, 0x60] {
        push(&mut bits, &mut pos, v, 7);
    }
    push(&mut bits, &mut pos, 0, 1); // p0
    push(&mut bits, &mut pos, 0, 1); // p1
    // Indices all 0 -> picks endpoint 0 identically for all 16 pixels.
    let bc7_block = bits.to_le_bytes();
    let dds_bc7 = build_synthetic_dds_dx10(4, 4, DXGI_FORMAT_BC7_UNORM, 1, &bc7_block);
    let dec_bc7 = decode_dds(&dds_bc7).unwrap();
    assert_eq!(&dec_bc7.mip_levels()[0][0..4], &[0xA0, 0x60, 0xE0, 0xC0]);

    // BC7 reserved mode byte 0x00 -> transparent black without panicking.
    let dec_bc7_res = decode_dds(&build_synthetic_dds_dx10(
        4,
        4,
        DXGI_FORMAT_BC7_UNORM,
        1,
        &[0u8; 16],
    ))
    .unwrap();
    assert_eq!(&dec_bc7_res.mip_levels()[0][0..4], &[0, 0, 0, 0]);

    // 7. Unsupported DXGI format (e.g. BC6H = 95) fails cleanly with DdsCodec error.
    let bad_dxgi = build_synthetic_dds_dx10(4, 4, 95, 1, &[0u8; 16]);
    assert!(matches!(
        decode_dds(&bad_dxgi),
        Err(TexturePackError::DdsCodec(msg)) if msg.contains("95")
    ));

    // Oversized DDS dimensions fail cleanly.
    let huge_dds = build_synthetic_dds_dx10(
        MAX_OVERRIDE_TEXTURE_DIM + 1,
        4,
        DXGI_FORMAT_BC1_UNORM,
        1,
        &[0u8; 8],
    );
    assert!(matches!(
        decode_dds(&huge_dds),
        Err(TexturePackError::DimensionsExceedLimit { .. })
    ));
}

#[test]
fn bc7_mode2_all_64_partitions_match_anchors_and_subset_assignments() {
    // Khronos DFS sec. 19 3-subset anchor tables for subsets 1 and 2.
    const ANCHOR3_1: [usize; 64] = [
        3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6,
        8, 5, 15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8,
        5, 10, 5, 10, 8, 13, 15, 12, 3, 3,
    ];
    const ANCHOR3_2: [usize; 64] = [
        15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3,
        15, 6, 10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15,
        15, 15, 15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
    ];
    // Spot-checked Khronos partitions 19, 25, 36, 47, 63 (2 bits/texel).
    const SPOT_EXPECTED: [(usize, u32); 5] = [
        (19, 0x55A0_A0A0),
        (25, 0xAAA5_9090),
        (36, 0x00AA_5500),
        (47, 0x6666_6600),
        (63, 0x2A4A_5254),
    ];

    for partition in 0..64usize {
        // Encode Mode 2 block: subset 0 = Red, subset 1 = Green, subset 2 = Blue, all indices 0.
        let mut bits: u128 = 0b100; // Mode 2 (bit 2 set)
        let mut pos = 3u32;
        let push = |bits: &mut u128, pos: &mut u32, val: u32, count: u32| {
            *bits |= u128::from(val & ((1u32 << count) - 1)) << *pos;
            *pos += count;
        };
        push(&mut bits, &mut pos, partition as u32, 6);
        for r in [31, 31, 0, 0, 0, 0] {
            push(&mut bits, &mut pos, r, 5);
        }
        for g in [0, 0, 31, 31, 0, 0] {
            push(&mut bits, &mut pos, g, 5);
        }
        for b in [0, 0, 0, 0, 31, 31] {
            push(&mut bits, &mut pos, b, 5);
        }
        let dds = build_synthetic_dds_dx10(
            4,
            4,
            DXGI_FORMAT_BC7_UNORM,
            1,
            &bits.to_le_bytes(),
        );
        let decoded = decode_dds(&dds).unwrap();
        let px = &decoded.mip_levels()[0];

        let mut observed_mask = 0u32;
        let mut counts = [0usize; 3];
        for i in 0..16usize {
            let rgba = &px[i * 4..i * 4 + 4];
            let sub = match rgba {
                [255, 0, 0, 255] => 0u32,
                [0, 255, 0, 255] => 1u32,
                [0, 0, 255, 255] => 2u32,
                other => panic!("partition {partition} texel {i}: unexpected {other:?}"),
            };
            counts[sub as usize] += 1;
            observed_mask |= sub << (i * 2);
        }
        assert_eq!(observed_mask & 3, 0, "partition {partition} texel 0 must be subset 0");
        assert_eq!(
            (observed_mask >> (ANCHOR3_1[partition] * 2)) & 3,
            1,
            "partition {partition} anchor1 mismatch"
        );
        assert_eq!(
            (observed_mask >> (ANCHOR3_2[partition] * 2)) & 3,
            2,
            "partition {partition} anchor2 mismatch"
        );
        assert!(
            counts[0] > 0 && counts[1] > 0 && counts[2] > 0,
            "partition {partition} must cover all 3 subsets"
        );
        if let Some(&(_, expected_mask)) = SPOT_EXPECTED.iter().find(|&&(p, _)| p == partition) {
            assert_eq!(
                observed_mask, expected_mask,
                "partition {partition} mask mismatch"
            );
        }
    }
}

#[test]
fn rt64_rtz_pack_with_rt64_json_and_dds_matches_rt64_v5_and_autopath_rice() {
    let dir = TempDir::new("community-rtz");
    // Build a 4x2 RGBA16 tile and compute its admitted MIT RT64 v5 hash.
    let pixels: [u8; 16] = [
        0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE,
        0xF1,
    ];
    let mut tmem = empty_tmem();
    write_tmem_row_bytes(&mut tmem, 0, 1, 0, &pixels[0..8], false);
    write_tmem_row_bytes(&mut tmem, 0, 1, 1, &pixels[8..16], false);
    let tile = make_tile_binding(0, 1, 4, 2, 0, 2, 0, TLUT_MODE_DISABLED);
    let rt64 = compute_admitted_rt64_v5_hash(&tmem, tile).unwrap();

    // Pure cyan BC1 DDS via explicit extensionless path; magenta RGBA8 DDS via `autoPath: "rice"` empty path.
    let mut bc1_cyan = [0u8; 8];
    bc1_cyan[0..2].copy_from_slice(&0x07FFu16.to_le_bytes());
    bc1_cyan[2..4].copy_from_slice(&0x0000u16.to_le_bytes());
    let dds_cyan = build_synthetic_dds_fourcc(4, 4, b"DXT1", &bc1_cyan);
    let dds_magenta = encode_dds_rgba8(4, 4, &[&[255, 0, 255, 255].repeat(16)]).unwrap();

    let rt64_second = 0xDEAD_BEEF_1234_5678u64;
    let rt64_json = format!(
        r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rice"}},"textures":[{{"hashes":{{"rt64":"{}"}},"path":"tex/cyan_tile"}},{{"hashes":{{"rt64":"{rt64_second:016x}","rice":"aabbccdd#0#2"}},"path":""}}]}}"#,
        rt64.to_hex()
    );
    let rtz_bytes = zip_pack::build_synthetic_zip_with_methods(&[
        ("rt64.json", rt64_json.as_bytes(), 93),
        ("tex/cyan_tile.dds", &dds_cyan, 93),
        ("assets/SYNTH#AABBCCDD#0#2_all.dds", &dds_magenta, 93),
    ]);
    let rtz_path = dir.path().join("synth_pack.rtz");
    fs::write(&rtz_path, &rtz_bytes).unwrap();

    let control = TexturePackControl::new();
    let staged = control
        .stage_override_dir(&rtz_path, None, false)
        .expect("stage .rtz pack");
    assert_eq!(staged.report().pack_format, TexturePackFormat::Rt64Rtz);
    assert_eq!(staged.report().pack_name, "synth_pack.rtz");
    assert_eq!(staged.report().matched.len(), 2);
    control.commit_staged(staged).unwrap();
    assert!(control.has_rt64_overrides());

    let dummy_native = TextureHash::from_rgba8(1, 1, &[1, 2, 3, 255]).unwrap();
    let (lk, st) = control.poll_or_request_tile_override(dummy_native, Some(rt64.hash));
    assert_eq!(lk, OverrideLookupKey::Rt64(rt64.hash));
    assert!(matches!(st, OverrideLoadStatus::Pending));
    let _ = control.poll_or_request_tile_override(dummy_native, Some(rt64_second));
    assert!(control.wait_for_pending_overrides(Duration::from_secs(5)));
    match control.poll_or_request_lookup(OverrideLookupKey::Rt64(rt64.hash)) {
        OverrideLoadStatus::Ready(img) => {
            assert_eq!(&img.mip_levels()[0][0..4], &[0, 255, 255, 255]);
        }
        other => panic!("expected Ready cyan BC1 DDS from Zstd .rtz, got {other:?}"),
    }
    match control.poll_or_request_lookup(OverrideLookupKey::Rt64(rt64_second)) {
        OverrideLoadStatus::Ready(img) => {
            assert_eq!(&img.mip_levels()[0][0..4], &[255, 0, 255, 255]);
        }
        other => panic!("expected Ready magenta DDS via autoPath:rice, got {other:?}"),
    }
}

#[test]
fn rt64_json_rejects_multibyte_utf8_straddling_unicode_escape_without_panicking() {
    let dir = TempDir::new("rt64-json-utf8-escape");
    // UTF-8 bytes for `{"a":"\u123<U+00E9>"}` where the 2-byte char straddles `pos + 4`.
    let malformed_json: &[u8] = b"{\"a\":\"\\u123\xC3\xA9\"}";
    let rtz_bytes = zip_pack::build_synthetic_zip_with_methods(&[("rt64.json", malformed_json, 0)]);
    let rtz_path = dir.path().join("bad_escape.rtz");
    fs::write(&rtz_path, &rtz_bytes).unwrap();

    let err = stage_pack_path(&rtz_path, None, None, false)
        .expect_err("malformed \\u escape straddling multi-byte UTF-8 must return Err");
    assert!(
        matches!(err, TexturePackError::ZipArchive(ref msg) if msg.contains("invalid \\u escape")),
        "expected ZipArchive invalid \\u escape error, got {err:?}"
    );
}

#[test]
fn rtz_with_unused_oversize_low_mip_cache_stages_and_refuses_direct_reads() {
    let dir = TempDir::new("rtz-low-mip-cache");
    let rt64_hash = 0x1234_5678_9abc_def0u64;
    let dds = encode_dds_rgba8(4, 4, &[&[40, 180, 220, 255].repeat(16)]).unwrap();
    let rt64_json = format!(
        r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"}},"textures":[{{"hashes":{{"rt64":"{rt64_hash:016x}"}},"path":"tex/tile.dds"}}]}}"#
    );
    let mod_json = br#"{"id":"synth.pack","game_id":"SYNTH","version":"1.0.0"}"#;
    let oversized_cache_bytes = 215_264_768u64; // >64 MiB RT64 low-mip cache sidecar

    let rtz_bytes = zip_pack::build_synthetic_zip_with_declared_sizes(&[
        ("mod.json", mod_json, 8, None),
        ("rt64.json", rt64_json.as_bytes(), 93, None),
        ("tex/tile.dds", &dds, 93, None),
        (
            "rt64-low-mip-cache.bin",
            b"placeholder",
            93,
            Some(oversized_cache_bytes),
        ),
    ]);
    let rtz_path = dir.path().join("synth_with_cache.rtz");
    fs::write(&rtz_path, &rtz_bytes).unwrap();

    // 1. Staging succeeds cleanly, ignoring the unused >64 MiB sidecar blob.
    let staged = stage_pack_path(&rtz_path, None, None, false)
        .expect(".rtz with unused >64 MiB rt64-low-mip-cache.bin must stage cleanly");
    assert_eq!(staged.report().pack_format, TexturePackFormat::Rt64Rtz);
    assert_eq!(staged.matched_count(), 1);
    assert!(!staged.has_blocking_errors());

    let control = TexturePackControl::new();
    control.commit_staged(staged).unwrap();
    let _ = control.poll_or_request_lookup(OverrideLookupKey::Rt64(rt64_hash));
    assert!(control.wait_for_pending_overrides(Duration::from_secs(5)));
    match control.poll_or_request_lookup(OverrideLookupKey::Rt64(rt64_hash)) {
        OverrideLoadStatus::Ready(img) => {
            assert_eq!(&img.mip_levels()[0][0..4], &[40, 180, 220, 255]);
        }
        other => panic!("expected Ready texture from .rtz with sidecar cache, got {other:?}"),
    }

    // 2. Directly reading the >64 MiB entry via `read_entry_bytes` or
    // `read_entry_prefix` is strictly refused at the per-entry cap.
    let archive = ZipPackArchive::open(&rtz_path, ZipPackLimits::default()).unwrap();
    let cache_idx = archive
        .entries()
        .iter()
        .position(|e| e.name == "rt64-low-mip-cache.bin")
        .expect("cache entry present in central directory");
    let read_err = archive
        .read_entry_bytes(cache_idx)
        .expect_err("read_entry_bytes must reject >64 MiB entry");
    assert!(
        matches!(read_err, TexturePackError::ZipArchive(ref msg) if msg.contains("exceeds") && msg.contains("byte cap")),
        "expected per-entry cap error, got {read_err:?}"
    );
    let prefix_err = archive
        .read_entry_prefix(cache_idx, 256)
        .expect_err("read_entry_prefix must reject >64 MiB entry");
    assert!(
        matches!(prefix_err, TexturePackError::ZipArchive(ref msg) if msg.contains("exceeds") && msg.contains("byte cap")),
        "expected per-entry cap error on prefix read, got {prefix_err:?}"
    );

    // 3. Streaming deflate zip-bomb defense: an entry declaring 16 bytes whose
    // compressed stream inflates to 4096 bytes fails loudly without over-reading.
    let bomb_payload = vec![0x41u8; 4096];
    let bomb_zip = zip_pack::build_synthetic_zip_with_declared_sizes(&[(
        "bomb.bin",
        &bomb_payload,
        8,
        Some(16),
    )]);
    let bomb_path = dir.path().join("bomb.zip");
    fs::write(&bomb_path, &bomb_zip).unwrap();
    let bomb_archive = ZipPackArchive::open(&bomb_path, ZipPackLimits::default()).unwrap();
    assert!(
        matches!(
            bomb_archive.read_entry_bytes(0),
            Err(TexturePackError::ZipArchive(ref msg)) if msg.contains("decompressed to 17 bytes (declared 16)")
        ),
        "lying-CDH deflate bomb must trip cap + 1 sentinel"
    );

    // 4. Total archive uncompressed cap (>4 GiB) is still rejected upfront on open.
    let total_bomb = zip_pack::build_synthetic_zip_with_declared_sizes(&[(
        "rt64-low-mip-cache.bin",
        b"x",
        93,
        Some(MAX_ZIP_PACK_TOTAL_BYTES + 1),
    )]);
    let total_bomb_path = dir.path().join("total_bomb.rtz");
    fs::write(&total_bomb_path, &total_bomb).unwrap();
    assert!(
        matches!(
            ZipPackArchive::open(&total_bomb_path, ZipPackLimits::default()),
            Err(TexturePackError::ZipArchive(ref msg)) if msg.contains("total decompressed size")
        ),
        "total uncompressed size above MAX_ZIP_PACK_TOTAL_BYTES must be rejected upfront"
    );

    // 5. An oversized (>64 MiB) texture entry itself is still reported invalid on staging.
    let big_tex = zip_pack::build_synthetic_zip_with_declared_sizes(&[(
        "tex/giant.dds",
        &dds,
        93,
        Some(MAX_OVERRIDE_FILE_BYTES + 1),
    )]);
    let big_tex_path = dir.path().join("giant_tex.rtz");
    fs::write(&big_tex_path, &big_tex).unwrap();
    let staged_big = stage_pack_path(&big_tex_path, None, None, false).unwrap();
    assert!(staged_big.has_blocking_errors());
    assert!(matches!(
        staged_big.report().invalid.as_slice(),
        [InvalidTextureFile {
            reason: InvalidTextureFileReason::FileTooLarge { .. },
            ..
        }]
    ));
}

#[test]
fn looks_like_texture_pack_zip_accepts_rt64_with_mod_json_and_rejects_rom_or_non_texture_mod() {
    let dir = TempDir::new("looks-like-pack-zip");
    let dds = encode_dds_rgba8(4, 4, &[&[10, 20, 30, 255].repeat(16)]).unwrap();
    let png = encode_rgba8_png(2, 2, &[255, 0, 0, 255].repeat(4)).unwrap();
    let rt64_json = br#"{"configuration":{"configurationVersion":3,"hashVersion":5},"textures":[]}"#;
    let mod_json = br#"{"id":"synth.pack","game_id":"SYNTH","version":"1.0.0"}"#;

    // 1. RT64 .zip containing both `rt64.json` + `mod.json` + `.dds` (plus >64 MiB sidecar) -> true.
    let rt64_with_mod = dir.path().join("rt64_with_mod.zip");
    fs::write(
        &rt64_with_mod,
        zip_pack::build_synthetic_zip_with_declared_sizes(&[
            ("mod.json", mod_json, 8, None),
            ("rt64.json", rt64_json, 93, None),
            ("tex/0123456789abcdef.dds", &dds, 93, None),
            (
                "rt64-low-mip-cache.bin",
                b"cache",
                93,
                Some(MAX_OVERRIDE_FILE_BYTES + 4096),
            ),
        ]),
    )
    .unwrap();
    assert!(looks_like_texture_pack_zip(&rt64_with_mod));

    // 2. Pure `mod.json` archive (no `rt64.json`) -> false.
    let mod_only = dir.path().join("mod_only.zip");
    fs::write(
        &mod_only,
        zip_pack::build_synthetic_zip(&[("mod.json", mod_json, false)]),
    )
    .unwrap();
    assert!(!looks_like_texture_pack_zip(&mod_only));

    // 3. Non-texture code mod (`mod.json` + `thumb.png`, no `rt64.json`) -> false.
    let code_mod_with_thumb = dir.path().join("code_mod.zip");
    fs::write(
        &code_mod_with_thumb,
        zip_pack::build_synthetic_zip(&[("mod.json", mod_json, false), ("thumb.png", &png, false)]),
    )
    .unwrap();
    assert!(!looks_like_texture_pack_zip(&code_mod_with_thumb));

    // 4. `mod.json` + `rt64.json` with NO texture files -> false.
    let mod_and_rt64_no_tex = dir.path().join("mod_rt64_no_tex.zip");
    fs::write(
        &mod_and_rt64_no_tex,
        zip_pack::build_synthetic_zip(&[
            ("mod.json", mod_json, false),
            ("rt64.json", rt64_json, false),
        ]),
    )
    .unwrap();
    assert!(!looks_like_texture_pack_zip(&mod_and_rt64_no_tex));

    // 5. ROM `.zip` (even if accompanied by `rt64.json`, `mod.json`, and `.dds`) -> false.
    let rom_zip = dir.path().join("rom.zip");
    fs::write(
        &rom_zip,
        zip_pack::build_synthetic_zip(&[
            ("mod.json", mod_json, false),
            ("rt64.json", rt64_json, false),
            ("tex/tile.dds", &dds, false),
            ("synthetic.z64", b"fake-rom-bytes", false),
        ]),
    )
    .unwrap();
    assert!(!looks_like_texture_pack_zip(&rom_zip));
    assert!(is_rom_zip_archive(&rom_zip));
}
