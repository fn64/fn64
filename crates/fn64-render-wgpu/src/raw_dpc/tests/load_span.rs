//! LoadTile/LoadBlock span rules (#273): inverted and over-limit spans are
//! hardware no-ops or 12-bit wrapped loads, never decode errors. The rules
//! and their paraLLEl-RDP citations live on `TileSize::load_tile_extent`
//! and `LoadBlockTexelCount::from_wire`.

use super::*;
use crate::tmem::{decode_tmem_command_for_hle, TmemLoadNoOpRule, TmemState};
use crate::TileIndex;

const IMAGE: u32 = 0x200;
/// Past the command bytes at `COMMAND_START`, for the wide wrapped loads.
const WIDE_IMAGE: u32 = 0x1100;
const TILE: u32 = 7;

/// RGBA16 image `width` texels wide at `IMAGE`, tile 7 at TMEM word 0 with
/// a two-word line, and an explicit 4x4 tile size so a no-op's untouched
/// size is distinguishable from any load's.
fn staged_prefix(width: u32) -> Vec<u32> {
    staged_prefix_at(width, IMAGE)
}

fn staged_prefix_at(width: u32, image: u32) -> Vec<u32> {
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 0, 2, width, image));
    words.extend(set_tile(0, TILE, 2, 0));
    words.extend([
        word(0, SET_TILE_SIZE, 0),
        TILE << 24 | (3 << 2) << 12 | (3 << 2),
    ]);
    words.extend(load_sync(0));
    words
}

fn load_tile(low_s: u32, low_t: u32, high_s: u32, high_t: u32) -> [u32; 2] {
    [
        word(0, LOAD_TILE, low_s << 12 | low_t),
        TILE << 24 | high_s << 12 | high_t,
    ]
}

fn load_block(low_s: u32, low_t: u32, high_s: u32, dxt: u32) -> [u32; 2] {
    [
        word(0, LOAD_BLOCK, low_s << 12 | low_t),
        TILE << 24 | high_s << 12 | dxt,
    ]
}

/// Decodes `staged_prefix` alone and then with `command` appended, and
/// checks the appended command is a no-op under `rule` that leaves TMEM
/// state (tile size, armed LoadSync, epochs, last load) and the resource
/// plan exactly as the prefix left them.
fn assert_no_op(command: [u32; 2], rule: TmemLoadNoOpRule) {
    let prefix = staged_prefix(8);
    let baseline = decode_raw_dpc(submit(packet(7, prefix.clone(), &[])), &RdpState::default())
        .expect("the staging prefix decodes");
    let mut words = prefix;
    words.extend(command);
    let decoded = decode_raw_dpc(submit(packet(7, words, &[])), &RdpState::default())
        .unwrap_or_else(|error| panic!("{rule:?} must decode as a hardware no-op: {error}"));
    let RawDpcCommandKind::TmemLoadNoOp(no_op) = decoded.commands()[4].kind() else {
        panic!(
            "{rule:?}: expected TmemLoadNoOp, got {:?}",
            decoded.commands()[4].kind()
        );
    };
    assert_eq!(no_op.rule(), rule);
    assert_eq!(no_op.tile().get(), TILE as u8);
    assert_eq!(
        decoded.staged_state().tmem(),
        baseline.staged_state().tmem(),
        "{rule:?} must not touch TMEM state"
    );
    assert!(
        decoded.staged_state().tmem().armed_load_sync().is_some(),
        "{rule:?} must not consume the armed LoadSync"
    );
    let tmem_accesses = |plan: &RawDpcResourcePlan| {
        plan.accesses()
            .iter()
            .filter(|access| access.purpose() != AccessPurpose::CommandDecode)
            .copied()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        tmem_accesses(decoded.resource_plan()),
        tmem_accesses(baseline.resource_plan()),
        "{rule:?} must declare no TMEM source or destination access"
    );
}

#[test]
fn load_tile_with_inverted_t_is_a_no_op() {
    // Integer T 3 down to 2; S is a normal 0..=3.
    assert_no_op(
        load_tile(0, 3 << 2, 3 << 2, 2 << 2),
        TmemLoadNoOpRule::LoadTileEmptyRows,
    );
}

#[test]
fn load_tile_inverted_t_wins_over_a_wrapped_s() {
    // paraLLEl-RDP tests T before width; both inverted is still a no-op.
    assert_no_op(
        load_tile(5 << 2, 3 << 2, 0, 0),
        TmemLoadNoOpRule::LoadTileEmptyRows,
    );
}

#[test]
fn load_tile_fraction_only_inversion_is_not_inverted() {
    // Raw T 0x0f > 0x0c, but the integer rows are both 3: one real row.
    let mut words = staged_prefix(8);
    words.extend(load_tile(0, 0x0f, 3 << 2, 0x0c));
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            words,
            &[(IMAGE + 3 * 16, IMAGE + 3 * 16 + 8)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadTile(load) = decoded.commands()[4].kind() else {
        panic!("expected a one-row LoadTile");
    };
    assert_eq!(load.transfer_plan().unwrap().row_count(), 1);
}

#[test]
fn load_tile_with_zero_wrapped_width_is_a_no_op() {
    // Integer high S is low S - 1: ((3 - 4) + 1) & 0xfff == 0.
    assert_no_op(
        load_tile(4 << 2, 0, 3 << 2, 0),
        TmemLoadNoOpRule::LoadTileZeroWidth,
    );
}

#[test]
fn load_tile_with_inverted_s_wraps_to_a_real_wide_row() {
    // Integer S 1023 down to 0: ((0 - 1023) + 1) & 0xfff == 3074 texels,
    // the narrowest wrapped width, read from texel 1023 onward. One RGBA16
    // row of 6148 bytes pads to 6152 and wraps around 4 KiB TMEM.
    let mut words = staged_prefix_at(1024, WIDE_IMAGE);
    words.extend(load_tile(1023 << 2, 0, 0, 0));
    let start = WIDE_IMAGE + 1023 * 2;
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(7, words, &[(start, start + 6152)])),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadTile(load) = decoded.commands()[4].kind() else {
        panic!("expected the wrapped LoadTile to be a real load");
    };
    let plan = load.transfer_plan().unwrap();
    assert_eq!(plan.words_per_row(), 769);
    assert_eq!(plan.row_count(), 1);
    assert_eq!(load.source_plan().total_bytes(), 6152);
    let size = decoded
        .staged_state()
        .tmem()
        .tile(TileIndex::try_new(TILE as u8).unwrap())
        .size()
        .unwrap();
    assert_eq!(
        (size.low_s().raw(), size.high_s().raw()),
        (1023 << 2, 0),
        "a real wrapped load latches its raw inverted bounds as the tile size"
    );
}

#[test]
fn load_block_with_zero_wrapped_count_is_a_no_op() {
    // High S is low S - 1: (4 - 5 + 1) & 0xfff == 0.
    assert_no_op(
        load_block(5, 0, 4, 0),
        TmemLoadNoOpRule::LoadBlockZeroTexels,
    );
}

#[test]
fn load_block_with_small_inversion_wraps_past_2048_and_is_a_no_op() {
    // (0 - 5 + 1) & 0xfff == 4092 > 2048.
    assert_no_op(
        load_block(5, 0, 0, 0),
        TmemLoadNoOpRule::LoadBlockOverTexelLimit,
    );
}

#[test]
fn load_block_over_2048_texels_is_a_no_op() {
    // 2049 texels, not inverted.
    assert_no_op(
        load_block(0, 0, 2048, 0),
        TmemLoadNoOpRule::LoadBlockOverTexelLimit,
    );
    // 4096 texels wraps the 12-bit count to zero.
    assert_no_op(
        load_block(0, 0, 4095, 0),
        TmemLoadNoOpRule::LoadBlockZeroTexels,
    );
}

#[test]
fn load_block_with_large_inversion_wraps_to_a_real_count() {
    // (0 - 2100 + 1) & 0xfff == 1997 texels from texel 2100 onward:
    // 3994 bytes padded to 4000.
    let mut words = staged_prefix_at(4096, WIDE_IMAGE);
    words.extend(load_block(2100, 0, 0, 0));
    let start = WIDE_IMAGE + 2100 * 2;
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(7, words, &[(start, start + 4000)])),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(load) = decoded.commands()[4].kind() else {
        panic!("expected the wrapped LoadBlock to be a real load");
    };
    assert_eq!(load.source_plan().total_bytes(), 4000);
    assert_eq!(load.transfer_plan().unwrap().transfer_words(), crate::tmem::TmemTransferWordCount::new(500));
}

#[test]
fn hle_decode_applies_the_same_no_op_rules() {
    let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
    let mut state = TmemState::default();
    for [w0, w1] in [
        set_texture_image(0, 0, 2, 8, IMAGE),
        set_tile(0, TILE, 2, 0),
        load_sync(0),
    ] {
        decode_tmem_command_for_hle(((w0 >> 24) & 0x3f) as u8, w0, w1, layout, &mut state).unwrap();
    }
    let before = state.clone();
    for [w0, w1] in [
        load_tile(0, 3 << 2, 3 << 2, 2 << 2),
        load_tile(4 << 2, 0, 3 << 2, 0),
        load_block(5, 0, 4, 0),
        load_block(0, 0, 2048, 0),
    ] {
        let load =
            decode_tmem_command_for_hle(((w0 >> 24) & 0x3f) as u8, w0, w1, layout, &mut state)
                .unwrap_or_else(|reason| panic!("HLE no-op {w0:#010x} {w1:#010x}: {reason:?}"));
        assert!(load.is_none(), "{w0:#010x} {w1:#010x} must load nothing");
        assert_eq!(
            state, before,
            "{w0:#010x} {w1:#010x} must not touch TMEM state"
        );
    }
}

/// Integer S 2 down to 0 wraps to ((0 - 2) + 1) & 0xfff == 4095 RGBA16
/// texels, 8190 bytes padded to 1024 words a row; 64 rows make 65,536
/// transfer words, one past `u16`. Rows are 4096 texels apart in a 1 MiB
/// layout so the 64 padded source reads are disjoint.
const SIXTY_FOUR_K_LAYOUT: u32 = 0x10_0000;
const SIXTY_FOUR_K_IMAGE: u32 = 0x8000;

fn sixty_four_k_word_load() -> [u32; 2] {
    load_tile(2 << 2, 0, 0, 63 << 2)
}

#[test]
fn wrapped_load_tile_of_exactly_65536_words_plans_and_binds_every_word() {
    let mut words = staged_prefix_at(4096, SIXTY_FOUR_K_IMAGE);
    words.extend(sixty_four_k_word_load());
    let sources: Vec<(u32, u32)> = (0..64)
        .map(|row| {
            let start = SIXTY_FOUR_K_IMAGE + (row * 4096 + 2) * 2;
            (start, start + 8192)
        })
        .collect();
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources_in_layout(
            SIXTY_FOUR_K_LAYOUT,
            7,
            words,
            &sources,
        )),
        &RdpState::default(),
    )
    .unwrap_or_else(|error| panic!("a 65,536-word LoadTile must decode: {error}"));
    let RawDpcCommandKind::LoadTile(load) = decoded.commands()[4].kind() else {
        panic!("expected the wrapped LoadTile to be a real load");
    };
    let plan = load.transfer_plan().unwrap();
    assert_eq!(plan.transfer_words().get(), 65_536);
    assert_eq!((plan.words_per_row(), plan.row_count()), (1024, 64));
    // The last word is row 63 (odd), column 1023, on a two-word line:
    // (0 + 1023 + 63 * 2) & 0x1ff.
    let last = crate::tmem::TmemTransferWordIndex::new(65_535);
    assert_eq!(plan.destination_word(last).unwrap(), (1023 + 63 * 2) & 0x1ff);
    assert!(plan.word_uses_odd_row_exchange(last).unwrap());
    assert!(plan
        .destination_word(crate::tmem::TmemTransferWordIndex::new(65_536))
        .is_err());
}

#[test]
fn hle_executes_a_wrapped_load_tile_of_exactly_65536_words() {
    let layout = PhysicalMemoryLayout::try_new(SIXTY_FOUR_K_LAYOUT).unwrap();
    let mut state = TmemState::default();
    for [w0, w1] in [
        set_texture_image(0, 0, 2, 4096, SIXTY_FOUR_K_IMAGE),
        set_tile(0, TILE, 2, 0),
        load_sync(0),
    ] {
        decode_tmem_command_for_hle(((w0 >> 24) & 0x3f) as u8, w0, w1, layout, &mut state).unwrap();
    }
    let [w0, w1] = sixty_four_k_word_load();
    let load = decode_tmem_command_for_hle(((w0 >> 24) & 0x3f) as u8, w0, w1, layout, &mut state)
        .unwrap_or_else(|reason| panic!("HLE must decode a 65,536-word LoadTile: {reason:?}"))
        .expect("a real load");
    assert_eq!(load.transfer_words.get(), 65_536);
    let mut shadow = crate::tmem::PhysicalTmemState::try_new()
        .unwrap()
        .snapshot_for_hle();
    let mut read_words = 0_u32;
    shadow
        .apply_load(&load, |address, bytes| {
            read_words += 1;
            bytes.fill((address >> 3) as u8);
            true
        })
        .unwrap_or_else(|error| panic!("HLE must execute all 65,536 words: {error}"));
    assert_eq!(read_words, 65_536);
}

/// I8, sl 4081 down to sh 0: ((0 - 4081) + 1) & 0xfff == 16 texels, two
/// words, from TMEM word 511: the sweep writes words 511 and 0 only. A
/// `[min, max]` footprint would mark every word valid.
#[test]
fn hle_wrapped_load_block_marks_only_the_words_it_sweeps_valid() {
    use crate::tmem::TmemByteSource;

    let layout = PhysicalMemoryLayout::try_new(SIXTY_FOUR_K_LAYOUT).unwrap();
    let mut state = TmemState::default();
    for [w0, w1] in [
        set_texture_image(0, 4, 1, 4096, SIXTY_FOUR_K_IMAGE),
        [word(0, SET_TILE, 4 << 21 | 1 << 19 | 1 << 9 | 511), TILE << 24],
        load_sync(0),
    ] {
        decode_tmem_command_for_hle(((w0 >> 24) & 0x3f) as u8, w0, w1, layout, &mut state).unwrap();
    }
    let [w0, w1] = load_block(4081, 0, 0, 0);
    let load = decode_tmem_command_for_hle(((w0 >> 24) & 0x3f) as u8, w0, w1, layout, &mut state)
        .unwrap()
        .expect("a real load");
    assert_eq!(load.transfer_words.get(), 2);
    let mut shadow = crate::tmem::PhysicalTmemState::try_new()
        .unwrap()
        .snapshot_for_hle();
    shadow
        .apply_load(&load, |_, bytes| {
            bytes.fill(0x5a);
            true
        })
        .unwrap();
    for word in 0..512_u16 {
        assert_eq!(
            shadow.valid_byte(word * 8).is_some(),
            word == 0 || word == 511,
            "TMEM word {word}"
        );
    }
}

/// A distinct byte per source word, so a wrapped word that overwrote an
/// earlier one is visible.
fn source_word_value(address: u32) -> u8 {
    (address / 8 % 251) as u8
}

/// Decodes a LoadBlock of `format`/`size` texels `low_s..=high_s` into
/// tile 7 (`line` words, TMEM word `tmem`) through the HLE path, and
/// applies it to a fresh TMEM, every source word filled with
/// `source_word_value`.
fn hle_block(
    format: u32,
    size: u32,
    line: u32,
    tmem: u32,
    high_s: u32,
    dxt: u32,
) -> (u32, crate::tmem::HlePhysicalTmemShadow) {
    let layout = PhysicalMemoryLayout::try_new(SIXTY_FOUR_K_LAYOUT).unwrap();
    let mut state = TmemState::default();
    for [w0, w1] in [
        set_texture_image(0, format, size, 4096, SIXTY_FOUR_K_IMAGE),
        [
            word(0, SET_TILE, format << 21 | size << 19 | line << 9 | tmem),
            TILE << 24,
        ],
        load_sync(0),
    ] {
        decode_tmem_command_for_hle(((w0 >> 24) & 0x3f) as u8, w0, w1, layout, &mut state).unwrap();
    }
    let [w0, w1] = load_block(0, 0, high_s, dxt);
    let load = decode_tmem_command_for_hle(((w0 >> 24) & 0x3f) as u8, w0, w1, layout, &mut state)
        .unwrap()
        .expect("a real load");
    let mut shadow = crate::tmem::PhysicalTmemState::try_new()
        .unwrap()
        .snapshot_for_hle();
    shadow
        .apply_load(&load, |address, bytes| {
            bytes.fill(source_word_value(address));
            true
        })
        .unwrap();
    (load.transfer_words.get(), shadow)
}

fn valid_words(shadow: &crate::tmem::HlePhysicalTmemShadow) -> Vec<u16> {
    use crate::tmem::TmemByteSource;
    (0..512_u16)
        .filter(|word| shadow.valid_byte(word * 8).is_some())
        .collect()
}

/// I8 blocks with DXT 0x800 and a one-word line advance two words per
/// source word. The words they step over keep their prior state, here
/// undefined, as `fn64-render-reference` leaves them: from word 0 the block
/// writes words 0, 2, 4 and 6; from word 511 it writes 511 and, wrapping, 1,
/// and leaves word 0 alone.
#[test]
fn hle_strided_load_block_leaves_the_words_it_steps_over_undefined() {
    let (_, from_zero) = hle_block(4, 1, 1, 0, 31, 0x800);
    assert_eq!(valid_words(&from_zero), [0, 2, 4, 6]);
    let (_, from_last) = hle_block(4, 1, 1, 511, 15, 0x800);
    assert_eq!(valid_words(&from_last), [1, 511]);
}

/// A strided block lands only the words whose destination, relative to the
/// tile base, stays inside TMEM (paraLLEl-RDP `update_tmem_16` and
/// `update_tmem_32`; see `landed_block_words`).
///
/// RGBA32, 1,026 texels, line 1, DXT 0x800: word `X` targets slot `3X`, so
/// words 0..=170 land. Word 171 would wrap onto slot 0, and words 172 and
/// 343 onto slot 4, which no landed word writes.
///
/// RGBA16, 1,200 texels, line 1, DXT 0x800: word `X` targets word `2X`, so
/// words 0..=255 land, and word 256 does not wrap onto word 0.
#[test]
fn hle_strided_load_block_drops_words_whose_destination_passes_tmem_end() {
    use crate::tmem::TmemByteSource;

    let (landed, split) = hle_block(0, 3, 1, 0, 1025, 0x800);
    assert_eq!(landed, 171);
    let first = Some(source_word_value(SIXTY_FOUR_K_IMAGE));
    assert_eq!(split.valid_byte(0), first, "low half of slot 0");
    assert_eq!(split.valid_byte(2048), first, "high half of slot 0");
    assert_eq!(split.valid_byte(16), None, "low half of slot 4");
    assert_eq!(split.valid_byte(2048 + 16), None, "high half of slot 4");

    let (landed, linear) = hle_block(0, 2, 1, 0, 1199, 0x800);
    assert_eq!(landed, 256);
    assert_eq!(linear.valid_byte(0), first, "word 0");
}
