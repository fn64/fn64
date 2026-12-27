//! An RGBA32 `LoadBlock` driven through the whole raw-DPC stack: decode,
//! plan, captured source, physical TMEM transaction, publication, then the
//! committed reader and a one-cycle point-sampled texrect.
//!
//! The source image is synthetic: 32 texels whose red, green and blue each
//! hold a distinct five-bit code, so an RGBA16 target still tells every
//! texel apart.

use super::*;

/// 8x4 texels. DXT `0x200` is 2048 over the image's four 64-bit words per
/// row, so rows 1 and 3 take the odd-row exchange.
const IMAGE_WIDTH: u32 = 8;
const IMAGE_HEIGHT: u32 = 4;
const TEXELS: u32 = IMAGE_WIDTH * IMAGE_HEIGHT;
const LOAD_DXT: u32 = 0x200;
const SOURCE_ADDRESS: u32 = 0x200;
const RENDER_TILE: u32 = 0;
const LOAD_TILE: u32 = 7;

/// RGBA32 at texel `index`: five-bit R, G and B codes that are each a
/// different permutation of 0..32, with the low three bits set so a
/// truncating quantizer and a rounding one disagree.
fn texel(index: u32) -> [u8; 4] {
    let code = |value: u32| ((value % 32) << 3 | 0b101) as u8;
    [
        code(index),
        code(31 - index),
        code(index * 7 + 3),
        0x80 | index as u8,
    ]
}

fn source_bytes() -> Vec<u8> {
    (0..TEXELS).flat_map(texel).collect()
}

/// `SetTile` for an RGBA (format 0) 32-bit (size code 3) tile.
fn set_rgba32_tile(tile: u32, line: u32, tmem: u32) -> [u32; 2] {
    [word(SET_TILE, 3 << 19 | line << 9 | tmem), tile << 24]
}

/// The libultra `gDPLoadTextureBlock` shape for a 32-bit image: a 32-bit
/// `line == 0` load tile, then the render tile with
/// `line = width * 2 / 8` words (two bytes per texel per half).
fn rgba32_load_words() -> Vec<u32> {
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 3, IMAGE_WIDTH, SOURCE_ADDRESS));
    words.extend(set_rgba32_tile(LOAD_TILE, 0, 0));
    words.extend(load_sync());
    words.extend([
        word(LOAD_BLOCK, 0),
        LOAD_TILE << 24 | (TEXELS - 1) << 12 | LOAD_DXT,
    ]);
    words.extend(set_rgba32_tile(RENDER_TILE, IMAGE_WIDTH * 2 / 8, 0));
    words.extend(set_tile_size_words(
        RENDER_TILE,
        (IMAGE_WIDTH - 1) << 2,
        (IMAGE_HEIGHT - 1) << 2,
    ));
    words
}

fn render_tile() -> crate::TexrectTileBinding {
    let wrap = fn64_render::NeutralTileAddressMode {
        mirror: false,
        clamp: false,
    };
    crate::TexrectTileBinding::try_from_neutral(
        fn64_render::NeutralTileDescriptor {
            format: fn64_render::NeutralImageFormat::Rgba,
            size: fn64_render::NeutralPixelSize::Bits32,
            line_words: (IMAGE_WIDTH * 2 / 8) as u16,
            tmem_word_address: 0,
            palette: 0,
            s_mode: wrap,
            mask_s: 0,
            shift_s: 0,
            t_mode: wrap,
            mask_t: 0,
            shift_t: 0,
        },
        fn64_render::NeutralTileSize {
            low_s: 0,
            low_t: 0,
            high_s: ((IMAGE_WIDTH - 1) << 2) as u16,
            high_t: ((IMAGE_HEIGHT - 1) << 2) as u16,
        },
    )
    .unwrap()
}

/// `publish_composed` with this fixture's own source bytes instead of the
/// byte-index pattern, whose adjacent texels share five-bit codes.
fn publish_with_source(backend: &mut WgpuBackend, session: &mut RawDpcAbiSession, words: Vec<u32>) {
    let request = session.plan_request(capture(words));
    let planned = backend
        .plan_raw_dpc(request)
        .expect("fixture plans cleanly");
    let reads = planned.guest_read_plan().reads();
    assert_eq!(reads.len(), 1, "exactly the LoadBlock's source read");
    assert_eq!(reads[0].range().len(), TEXELS * 4);
    let read_capture = guest_read_capture(&planned, &source_bytes());
    let bound = session.finalize_and_submit(planned, read_capture).unwrap();
    let submission = bound.submission();
    let prepared = backend
        .execute_raw_dpc(bound)
        .expect("the RGBA32 fixture must execute");
    let staged = backend.staged_guest_render_target_writes(submission);
    let committed = session
        .commit_guest_render_target_writes(prepared, staged)
        .unwrap();
    let mut fabric = admitted_fabric();
    let token = fabric.pending_dpc_submission().unwrap().token;
    let ready = fabric.prepare_dpc_commit(token).unwrap();
    let capsule = session.seal_publication(committed, ready).unwrap();
    backend.publish_raw_dpc(capsule);
}

/// The loader and the reader must agree on where every RGBA32 texel lives.
/// Before the split-bank fix the load filled only bytes `[8i, 8i + 4)` of
/// each half's words, and the reader's first fetch of `(1, 0)` (low byte 2)
/// hit an unwritten byte.
#[test]
fn an_rgba32_load_block_reads_back_every_texel_through_the_committed_reader() {
    let (mut backend, mut session) = WgpuBackend::try_new().unwrap();
    configure_fill_target_height(&mut backend);
    let mut words = whole_target_fill_words();
    words.extend(rgba32_load_words());
    publish_with_source(&mut backend, &mut session, words);

    let committed = backend.physical_tmem();
    let row_bytes = (IMAGE_WIDTH * 2) as u16;
    for half in [0_u16, 0x800] {
        for address in half..half + row_bytes * IMAGE_HEIGHT as u16 {
            assert!(
                committed.byte_is_valid(address),
                "TMEM byte {address:#05x} of the loaded footprint must be defined"
            );
        }
    }
    let tile = render_tile();
    for t in 0..IMAGE_HEIGHT {
        for s in 0..IMAGE_WIDTH {
            let request = crate::PointSampleRequest::new(
                crate::PointSampleCoordinates::new(
                    crate::TextureCoordinateS10_5::from_raw((s << 5) as i16),
                    crate::TextureCoordinateS10_5::from_raw((t << 5) as i16),
                ),
                crate::TmemFirstRowParity::Even,
            );
            let sampled = crate::sample_committed_point(
                committed,
                tile.descriptor(),
                tile.size(),
                request,
                crate::TextureLutMode::Disabled,
            )
            .unwrap_or_else(|error| panic!("texel ({s}, {t}) must read back: {error:?}"));
            assert_eq!(
                sampled.texel().rgba8888(),
                texel(t * IMAGE_WIDTH + s),
                "texel ({s}, {t})"
            );
        }
    }
}

/// Program: both channels `(Zero - Zero) * Zero + Texel0`, the texel
/// passed through unchanged. Zero indices as in `FLAT_PRIM_*`.
const TEXEL0_COLOR: [u32; 4] = [8, 8, 16, 1];

const TEXEL0_ALPHA: [u32; 4] = [7, 7, 7, 1];

/// The published load drawn by the CPU texture-rectangle executor -- the
/// path whose `texture rectangle texel fetch failed ... is invalid` the
/// corpus reported -- as a one-cycle, point-sampled texrect stepping one
/// texel per pixel over all 8x4 texels. Every pixel must carry its own
/// source texel's RGBA16 colour.
///
/// The GPU triangle path is not this test's subject: `tmem_sample.wgsl`
/// still refuses every 32-bit direct decode by name
/// (`TMEM_SAMPLE_STATUS_UNSUPPORTED_FORMAT`), a sampler port, not a load.
#[test]
fn an_rgba32_load_block_draws_every_source_texel_through_a_one_cycle_texrect() {
    let (mut backend, mut session) = WgpuBackend::try_new().unwrap();
    configure_fill_target_height(&mut backend);
    let mut words = whole_target_fill_words();
    words.extend(rgba32_load_words());
    publish_with_source(&mut backend, &mut session, words);

    // One-cycle texrects cover `[ul, lr)` in whole pixels (see
    // `ONE_CYCLE_X0`'s derivation), so `lr` is one past the last pixel.
    let rectangle =
        texrect_words_in_target_stepping_at(RENDER_TILE, 0, 0, IMAGE_WIDTH, IMAGE_HEIGHT);
    let bytes: Vec<u8> = rectangle
        .iter()
        .flat_map(|word| word.to_be_bytes())
        .collect();
    let raw = crate::RawTextureRectangle::decode(0x24, &bytes).unwrap();
    let vertices = crate::texture_rectangle_vertices(raw, crate::CycleType::OneCycle).unwrap();
    let draw = crate::TexrectDraw::try_from_viewport_and_texcoords(
        vertices.viewport,
        vertices.vertex(0).texcoord(),
        vertices.vertex(3).texcoord(),
    )
    .unwrap();
    assert_eq!((draw.width(), draw.height()), (IMAGE_WIDTH, IMAGE_HEIGHT));

    let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
    let key = crate::targets::ColorTargetKey::try_new(
        layout.address(FILL_TARGET_ADDRESS).unwrap(),
        crate::targets::ColorTargetExtent::try_new(IMAGE_WIDTH, IMAGE_HEIGHT).unwrap(),
        crate::targets::ColorTargetFormat::Rgba16,
    )
    .unwrap();
    let registry = crate::targets::ColorTargetRegistry::try_new(layout, 1).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let combine = one_cycle_combine_words(TEXEL0_COLOR, TEXEL0_ALPHA);
    let mut resident = Some(vec![0; key.range().len() as usize]);
    let completed = crate::targets::execute_texture_rectangle_owned(
        &candidate,
        crate::OtherMode::from_wire(3 << 6, 0),
        draw,
        crate::targets::TexrectTileBindings::single(render_tile()),
        backend.physical_tmem(),
        crate::TextureLutMode::Disabled,
        crate::targets::TexrectShading::new(
            CombineParams::from_wire(combine[0], combine[1]),
            crate::Color4::from_wire(0),
            crate::PrimColor::from_wire(0, 0),
        ),
        crate::targets::TexrectBlendRegisters::new(
            crate::Color4::from_wire(0),
            crate::Color4::from_wire(0),
        ),
        None,
        &mut resident,
        &mut None,
        None,
    )
    .unwrap_or_else(|error| panic!("the RGBA32 texrect must execute: {error}"))
    .expect_visible("the 8x4 texrect covers the whole target");
    let pixels = completed.device_bytes().device_bytes();

    let mut drawn = std::collections::BTreeSet::new();
    for t in 0..IMAGE_HEIGHT {
        for s in 0..IMAGE_WIDTH {
            let offset = ((t * IMAGE_WIDTH + s) * 2) as usize;
            let actual = u16::from_be_bytes([pixels[offset], pixels[offset + 1]]);
            let [r, g, b, _] = texel(t * IMAGE_WIDTH + s);
            let color_bits =
                u16::from(r >> 3) << 11 | u16::from(g >> 3) << 6 | u16::from(b >> 3) << 1;
            assert_eq!(
                actual & !1,
                color_bits,
                "pixel ({s}, {t}) must carry texel ({s}, {t})'s five-bit colour"
            );
            assert_eq!(
                actual,
                expected_one_cycle_halfword(texel(t * IMAGE_WIDTH + s), TEXEL0_COLOR, TEXEL0_ALPHA),
                "pixel ({s}, {t}) against the combiner-run expectation"
            );
            drawn.insert(actual);
        }
    }
    assert_eq!(
        drawn.len(),
        TEXELS as usize,
        "positive control: every texel quantizes to its own RGBA16 value"
    );
}

/// The same image through a 16-bit load tile with `DXT = 0` -- the only
/// LoadBlock of this pairing paraLLEl-RDP accepts -- runs the 16-bit engine:
/// two source words per TMEM word, the odd one written last
/// (`TmemTransferLayout::MirroredLinear64`). Both writes of each TMEM word
/// travel through one physical transaction, so the committed bytes prove
/// the stager keeps the later one.
#[test]
fn an_rgba32_image_through_a_sixteen_bit_load_tile_commits_the_later_mirrored_word() {
    let (mut backend, mut session) = WgpuBackend::try_new().unwrap();
    configure_fill_target_height(&mut backend);
    let mut words = whole_target_fill_words();
    words.extend(set_texture_image(0, 3, IMAGE_WIDTH, SOURCE_ADDRESS));
    words.extend([word(SET_TILE, 2 << 19), LOAD_TILE << 24]);
    words.extend(load_sync());
    words.extend([word(LOAD_BLOCK, 0), LOAD_TILE << 24 | (TEXELS - 1) << 12]);
    publish_with_source(&mut backend, &mut session, words);

    let committed = backend.physical_tmem();
    let source = source_bytes();
    let tmem_words = TEXELS / 4;
    for tmem_word in 0..tmem_words {
        for lane in 0..8 {
            let address = (tmem_word * 8 + lane) as u16;
            let later = source[((2 * tmem_word + 1) * 8 + lane) as usize];
            assert_eq!(
                committed.valid_byte(address),
                Some(later),
                "TMEM byte {address:#05x} must hold source word {}'s lane {lane}",
                2 * tmem_word + 1
            );
        }
    }
    assert!(
        !committed.byte_is_valid((tmem_words * 8) as u16),
        "the mirrored load covers only half the source span"
    );
}
