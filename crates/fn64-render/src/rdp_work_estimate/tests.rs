use super::*;

const ONE_CYCLE: u32 = 0;
const TWO_CYCLE: u32 = 1;
const COPY: u32 = 2;
const FILL: u32 = 3;
const Z_COMPARE: u32 = 0x10;
const Z_UPDATE: u32 = 0x20;
const IMAGE_READ: u32 = 0x40;
const FORCE_BLEND: u32 = 0x4000;
const LEFT_MAJOR: bool = true;
const RIGHT_MAJOR: bool = false;

fn op(opcode: u32) -> [u32; 2] {
    [opcode << 24, 0]
}

/// Corners in 10.2: `(left, top, right, bottom)`.
fn corners(opcode: u32, (left, top, right, bottom): (u32, u32, u32, u32)) -> [u32; 2] {
    [opcode << 24 | right << 12 | bottom, left << 12 | top]
}

fn scissor((left, top, right, bottom): (u32, u32, u32, u32)) -> [u32; 2] {
    [SET_SCISSOR << 24 | left << 12 | top, right << 12 | bottom]
}

fn modes(cycle: u32, low: u32) -> [u32; 2] {
    [SET_OTHER_MODES << 24 | cycle << 20, low]
}

fn image(opcode: u32, size: u32) -> [u32; 2] {
    [opcode << 24 | size << 19 | 319, 0]
}

const fn q16(value: f64) -> i32 {
    (value * 65536.0) as i32
}

struct Edges {
    major_on_left: bool,
    y: [i32; 3],
    /// `(X, dX/dY)` for the high, middle and low edges.
    high: (i32, i32),
    middle: (i32, i32),
    low: (i32, i32),
}

fn triangle(edges: Edges) -> Vec<u32> {
    let [yh, ym, yl] = edges.y.map(|y| y as u32 & 0x3fff);
    vec![
        TRIANGLE_FIRST << 24 | u32::from(edges.major_on_left) << 23 | yl,
        ym << 16 | yh,
        edges.low.0 as u32,
        edges.low.1 as u32,
        edges.high.0 as u32,
        edges.high.1 as u32,
        edges.middle.0 as u32,
        edges.middle.1 as u32,
    ]
}

/// A strip with vertical edges, `left` to `right` in pixels.
fn strip(yh: i32, yl: i32, left: f64, right: f64) -> Vec<u32> {
    triangle(Edges {
        major_on_left: LEFT_MAJOR,
        y: [yh, yl, yl],
        high: (q16(left), 0),
        middle: (q16(right), 0),
        low: (q16(right), 0),
    })
}

fn walk(parts: &[&[u32]]) -> RdpWork {
    RdpWorkWalker::default()
        .walk(&parts.concat())
        .unwrap()
        .complete()
        .unwrap()
}

/// `parts` after a 320 by 240 scissor, an RGBA16 target and `cycle`.
fn draw(cycle: u32, low: u32, parts: &[&[u32]]) -> RdpWork {
    let setup = [
        scissor((0, 0, 1280, 960)),
        modes(cycle, low),
        image(SET_COLOR_IMAGE, 2),
    ]
    .concat();
    let mut walker = RdpWorkWalker::default();
    walker.walk(&setup).unwrap();
    walker.walk(&parts.concat()).unwrap().complete().unwrap()
}

/// The cost #1132 worked out by hand for a clear: 27 command words, three
/// syncs, 240 rows of 80 clocks and one primitive in 1PRIMITIVE mode.
#[test]
fn a_full_screen_clear_costs_what_1132_worked_out() {
    let mut words = Vec::new();
    words.extend(op(0x27));
    for _ in 0..19 {
        words.extend(modes(ONE_CYCLE, 0));
    }
    words.extend(op(0x27));
    words.extend(op(0x27));
    words.extend(modes(FILL | 8, 0));
    words.extend(image(SET_COLOR_IMAGE, 2));
    words.extend(op(0x37));
    words.extend(scissor((0, 0, 1280, 960)));
    words.extend(corners(FILL_RECTANGLE, (0, 0, 1276, 956)));
    let work = walk(&[&words]);
    assert_eq!(
        work,
        RdpWork {
            command_words: 27,
            rectangles: 1,
            rows: 240,
            fill_pixels: 320 * 240,
            fill_clocks: 80 * 240,
            atomic_primitives: 1,
            syncs: 3,
            ..RdpWork::default()
        }
    );
    let terms = RdpWorkModel::PROPOSED.terms(&work);
    assert_eq!(terms.half_clocks(), 2 * 21_206);
    assert_eq!(terms.cpu_cycles(), RdpCpuCycles::new(31_809));
}

#[test]
fn each_term_has_its_own_price() {
    // Distinct powers of ten keep a swapped or missing count visible.
    let work = RdpWork {
        command_words: 1,
        triangles: 10,
        rectangles: 7,
        rows: 100,
        one_cycle_pixels: 1_000,
        two_cycle_pixels: 10_000,
        copy_pixels: 7,
        copy_clocks: 100_000,
        fill_pixels: 7,
        fill_clocks: 1_000_000,
        z_compare_pixels: 1,
        z_update_pixels: 10,
        image_read_pixels: 100,
        force_blend_pixels: 1_000,
        atomic_primitives: 1,
        loads: 1,
        load_bytes: 7,
        load_transfer_clocks: 10,
        syncs: 1,
        full_syncs: 10,
        unsized_commands: 7,
    };
    let terms = RdpWorkModel::PROPOSED.terms(&work);
    // In RDP clocks: 1 and 2 a pixel, 1 a copy or fill clock, half for each of
    // the three memory flags, 8 a row, 16 a triangle, 35 for 1PRIMITIVE, 1 a
    // command word, 8 a load, 8 a sync and 32 a full sync.
    assert_eq!(
        terms,
        RdpWorkTerms {
            pixels: 2 * (1_000 + 20_000 + 100_000 + 1_000_000),
            memory: 111,
            rows: 2 * 800,
            triangles: 2 * 160,
            atomic_primitives: 2 * 35,
            command_words: 2,
            loads: 2 * (8 + 10),
            syncs: 2 * (8 + 320),
        }
    );
    assert_eq!(
        terms.half_clocks(),
        terms.named().iter().map(|(_, half)| half).sum()
    );
    assert_eq!(
        terms.half_clocks(),
        2_242_000 + 111 + 1_600 + 320 + 70 + 2 + 36 + 656
    );
}

#[test]
fn half_clocks_round_up_once_and_stop_at_the_end_of_the_range() {
    let cycles = |pixels| {
        RdpWorkTerms {
            pixels,
            ..RdpWorkTerms::default()
        }
        .cpu_cycles()
        .get()
    };
    assert_eq!([0, 1, 2, 3, 4, 5].map(cycles), [0, 1, 2, 3, 3, 4]);
    // Three terms of one half clock are 2.25 cycles, not three times 1.
    let split = RdpWorkTerms {
        pixels: 1,
        memory: 1,
        rows: 1,
        ..RdpWorkTerms::default()
    };
    assert_eq!(split.cpu_cycles().get(), 3);
    let most = RdpWork {
        two_cycle_pixels: u64::MAX,
        ..RdpWork::default()
    };
    assert_eq!(
        RdpWorkModel::PROPOSED.terms(&most).cpu_cycles().get(),
        u64::MAX
    );
    assert_eq!(most.merge(most), most);
}

#[test]
fn a_triangle_row_is_measured_at_the_middle_of_its_height() {
    // Right triangle, 8 lines, hypotenuse from x = 0 to x = 8. The middle of
    // line n is at x = n + 0.5, which rounds up to n + 1 pixels.
    for major_on_left in [LEFT_MAJOR, RIGHT_MAJOR] {
        let (vertical, slope) = ((0, 0), (0, q16(1.0)));
        let (high, middle) = if major_on_left {
            (vertical, slope)
        } else {
            (slope, vertical)
        };
        let words = triangle(Edges {
            major_on_left,
            y: [0, 32, 32],
            high,
            middle,
            low: middle,
        });
        let work = draw(ONE_CYCLE, 0, &[&words]);
        assert_eq!(
            (work.one_cycle_pixels, work.rows, work.triangles),
            (36, 8, 1)
        );
    }
}

#[test]
fn an_edge_starts_at_the_line_of_yh_and_not_at_yh() {
    // YH is 1.75 and the slope is 4, so line 1 is measured at y = 1.875,
    // 0.875 below XH: 3.5 pixels. Counted from YH itself it would be 1.
    let words = triangle(Edges {
        major_on_left: LEFT_MAJOR,
        y: [7, 8, 8],
        high: (0, 0),
        middle: (0, q16(4.0)),
        low: (0, 0),
    });
    let work = draw(ONE_CYCLE, 0, &[&words]);
    assert_eq!((work.one_cycle_pixels, work.rows), (4, 1));
}

#[test]
fn the_low_edge_takes_over_at_ym_and_starts_there() {
    // Lines 0 to 3 use XM, 10 wide. Lines 4 to 7 use XL from YM, with widths
    // 20.5, 21.5, 22.5 and 23.5.
    let words = triangle(Edges {
        major_on_left: LEFT_MAJOR,
        y: [0, 16, 32],
        high: (0, 0),
        middle: (q16(10.0), 0),
        low: (q16(20.0), q16(1.0)),
    });
    let work = draw(ONE_CYCLE, 0, &[&words]);
    assert_eq!(
        (work.one_cycle_pixels, work.rows),
        (4 * 10 + 21 + 22 + 23 + 24, 8)
    );
    // YM at 2.5: the middle of line 2 is on YM, and the low edge has it.
    let words = triangle(Edges {
        major_on_left: LEFT_MAJOR,
        y: [0, 10, 16],
        high: (0, 0),
        middle: (q16(10.0), 0),
        low: (q16(20.0), 0),
    });
    let work = draw(ONE_CYCLE, 0, &[&words]);
    assert_eq!(work.one_cycle_pixels, 2 * 10 + 2 * 20);
}

#[test]
fn reversed_and_empty_triangles_cost_only_their_setup() {
    let crossed = strip(0, 32, 20.0, 10.0);
    let upside_down = strip(32, 0, 10.0, 20.0);
    let flat = strip(32, 32, 10.0, 20.0);
    let work = draw(ONE_CYCLE | 8, Z_COMPARE, &[&crossed, &upside_down, &flat]);
    assert_eq!(
        work,
        RdpWork {
            command_words: 12,
            triangles: 3,
            ..RdpWork::default()
        }
    );
}

#[test]
fn the_scissor_clips_before_a_width_is_rounded() {
    // 9.5 to 21.25 is twelve pixels. The scissor starts at 10.5 and ends at
    // 20.0, which leaves 9.5: ten, and not the eleven of whole columns.
    let limits = scissor((42, 6, 80, 22));
    let strip = strip(0, 40, 9.5, 21.25);
    let work = draw(ONE_CYCLE, 0, &[&limits, &strip]);
    // Lines 1 to 5: the scissor cuts lines 1 and 5 to half their height.
    assert_eq!((work.one_cycle_pixels, work.rows), (50, 5));
}

#[test]
fn negative_coordinates_clip_to_the_scissor() {
    let work = draw(ONE_CYCLE, 0, &[&strip(-40, 8, -5.0, 3.0)]);
    assert_eq!((work.one_cycle_pixels, work.rows), (6, 2));
}

#[test]
fn a_field_scissor_keeps_one_parity() {
    for (odd, rows) in [(0, 3), (1, 2)] {
        let mut limits = scissor((0, 0, 1280, 960));
        limits[1] |= 1 << 25 | odd << 24;
        // Lines 2 to 6, for a triangle and for both rectangle cycle types.
        let shapes: [(u32, Vec<u32>); 3] = [
            (ONE_CYCLE, strip(8, 28, 0.0, 10.0)),
            (ONE_CYCLE, corners(FILL_RECTANGLE, (0, 8, 40, 28)).to_vec()),
            (FILL, corners(FILL_RECTANGLE, (0, 8, 36, 24)).to_vec()),
        ];
        for (cycle, shape) in shapes {
            let work = draw(cycle, 0, &[&limits, &shape]);
            assert_eq!(work.rows, rows, "cycle {cycle} odd {odd}");
            assert_eq!(work.one_cycle_pixels + work.fill_pixels, rows * 10);
        }
    }
    // Without the enable bit the parity bit means nothing.
    let mut limits = scissor((0, 0, 1280, 960));
    limits[1] |= 1 << 24;
    assert_eq!(
        draw(ONE_CYCLE, 0, &[&limits, &strip(8, 28, 0.0, 10.0)]).rows,
        5
    );
}

#[test]
fn rectangle_edges_follow_the_cycle_type() {
    // Corners 2.25, 3.25 to 10.5, 8.5.
    let edges = (9, 13, 42, 34);
    let size = |cycle, opcode: u32| {
        let mut words = corners(opcode, edges).to_vec();
        if opcode != FILL_RECTANGLE {
            words.extend([0, 0]);
        }
        let work = draw(cycle, 0, &[&words]);
        let pixels =
            work.one_cycle_pixels + work.two_cycle_pixels + work.copy_pixels + work.fill_pixels;
        assert_eq!(work.rectangles, 1);
        (pixels / work.rows, work.rows)
    };
    // One and two cycle: pixel centres, right and bottom excluded.
    assert_eq!(size(ONE_CYCLE, FILL_RECTANGLE), (10 - 2, 8 - 3));
    assert_eq!(size(TWO_CYCLE, TEXTURE_RECTANGLE), (10 - 2, 8 - 3));
    // Fill: whole pixels inside, right and bottom included.
    assert_eq!(size(FILL, FILL_RECTANGLE), (10 - 3 + 1, 8 - 4 + 1));
    // Copy: fractions dropped, right and bottom included.
    assert_eq!(size(COPY, TEXTURE_RECTANGLE), (10 - 2 + 1, 8 - 3 + 1));
    assert_eq!(size(COPY, TEXTURE_RECTANGLE_FLIP), (10 - 2 + 1, 8 - 3 + 1));
    // 2.75, 3.75 to 10.25, 8.25: the first centres inside are 3.5 and 4.5.
    let words = corners(FILL_RECTANGLE, (11, 15, 41, 33));
    let work = draw(ONE_CYCLE, 0, &[&words]);
    assert_eq!(
        (work.one_cycle_pixels, work.rows),
        ((10 - 3) * (8 - 4), 8 - 4)
    );
}

#[test]
fn an_empty_or_clipped_rectangle_draws_nothing() {
    let outside = corners(FILL_RECTANGLE, (1280, 0, 1400, 40));
    let reversed = corners(FILL_RECTANGLE, (80, 80, 40, 40));
    for cycle in [ONE_CYCLE, FILL] {
        let work = draw(cycle | 8, Z_UPDATE, &[&outside, &reversed]);
        assert_eq!(
            work,
            RdpWork {
                command_words: 2,
                rectangles: 2,
                ..RdpWork::default()
            }
        );
    }
}

#[test]
fn copy_and_fill_round_up_on_every_row() {
    let rect = |right| [corners(TEXTURE_RECTANGLE, (0, 0, right, 4)), [0, 0]].concat();
    // Nine pixels on two rows: three copy clocks a row.
    let copy = draw(COPY, 0, &[&rect(32)]);
    assert_eq!((copy.copy_pixels, copy.copy_clocks, copy.rows), (18, 6, 2));
    for (size, clocks) in [(1, 2), (2, 3), (3, 5)] {
        let fill = draw(
            FILL,
            0,
            &[
                &image(SET_COLOR_IMAGE, size),
                &corners(FILL_RECTANGLE, (0, 0, 32, 4)),
            ],
        );
        assert_eq!(
            (fill.fill_pixels, fill.fill_clocks),
            (18, 2 * clocks),
            "size {size}"
        );
    }
    // A fill-cycle triangle uses the same rate: 9.5 pixels a row is ten.
    let fill = draw(FILL, 0, &[&strip(0, 8, 0.0, 9.5)]);
    assert_eq!((fill.fill_pixels, fill.fill_clocks), (20, 6));
}

#[test]
fn memory_flags_count_only_in_the_cycles_that_use_them() {
    let shapes = [
        strip(0, 4, 0.0, 10.0),
        corners(FILL_RECTANGLE, (0, 0, 40, 4)).to_vec(),
    ];
    for shape in &shapes {
        let counts = |cycle, low| {
            let work = draw(cycle, low, &[shape]);
            [
                work.one_cycle_pixels,
                work.two_cycle_pixels,
                work.z_compare_pixels,
                work.z_update_pixels,
                work.image_read_pixels,
                work.force_blend_pixels,
            ]
        };
        assert_eq!(counts(ONE_CYCLE, 0), [10, 0, 0, 0, 0, 0]);
        assert_eq!(counts(ONE_CYCLE, Z_COMPARE), [10, 0, 10, 0, 0, 0]);
        assert_eq!(counts(TWO_CYCLE, Z_UPDATE), [0, 10, 0, 10, 0, 0]);
        assert_eq!(counts(TWO_CYCLE, IMAGE_READ), [0, 10, 0, 0, 10, 0]);
        assert_eq!(counts(ONE_CYCLE, FORCE_BLEND), [10, 0, 0, 0, 0, 10]);
        assert_eq!(
            counts(ONE_CYCLE, FORCE_BLEND | IMAGE_READ),
            [10, 0, 0, 0, 10, 0]
        );
        let all = Z_COMPARE | Z_UPDATE | IMAGE_READ | FORCE_BLEND;
        assert_eq!(counts(FILL, all)[2..], [0; 4]);
        assert_eq!(counts(COPY, all)[2..], [0; 4]);
    }
}

#[test]
fn loads_count_source_bytes_and_round_up_on_each_load() {
    let block = |last: u32| [LOAD_BLOCK << 24, last << 12 | 0x800];
    // Three RGBA16 texels, twice: six bytes and two clocks each time.
    let work = walk(&[&image(SET_TEXTURE_IMAGE, 2), &block(2), &block(2)]);
    assert_eq!(
        (work.loads, work.load_bytes, work.load_transfer_clocks),
        (2, 12, 4)
    );
    // The same coordinates of 32-bit texels.
    let work = walk(&[&image(SET_TEXTURE_IMAGE, 3), &block(2)]);
    assert_eq!((work.load_bytes, work.load_transfer_clocks), (12, 3));
    // More than 2048 texels move nothing. The load itself still counts.
    let work = walk(&[&image(SET_TEXTURE_IMAGE, 2), &block(2048)]);
    assert_eq!(
        (work.loads, work.load_bytes, work.unsized_commands),
        (1, 0, 0)
    );
    // A tile of 5 by 3 bytes.
    let tile = [LOAD_TILE << 24 | 4 << 12 | 8, 20 << 12 | 16];
    let work = walk(&[&image(SET_TEXTURE_IMAGE, 1), &tile]);
    assert_eq!((work.load_bytes, work.load_transfer_clocks), (15, 4));
    // Entries 4 to 7 of a palette are eight bytes, not the 32 TMEM receives.
    let palette = [LOAD_TLUT << 24 | 16 << 12, 28 << 12];
    let work = walk(&[&image(SET_TEXTURE_IMAGE, 2), &palette]);
    assert_eq!(
        (work.loads, work.load_bytes, work.load_transfer_clocks),
        (1, 8, 2)
    );
    let reversed = [LOAD_TLUT << 24 | 28 << 12, 16 << 12];
    assert_eq!(
        walk(&[&image(SET_TEXTURE_IMAGE, 2), &reversed]).load_bytes,
        0
    );
}

#[test]
fn syncs_split_by_kind_and_every_command_word_counts() {
    let words = [op(0x26), op(0x27), op(0x28), op(0x29), op(0x00), op(0x3a)].concat();
    let mut texrect = corners(TEXTURE_RECTANGLE, (0, 0, 0, 0)).to_vec();
    texrect.extend([0, 0]);
    let mut shaded = vec![0x0f << 24];
    shaded.extend([0; 43]);
    let work = draw(ONE_CYCLE, 0, &[&words, &texrect, &shaded]);
    assert_eq!((work.syncs, work.full_syncs), (3, 1));
    assert_eq!(work.command_words, 6 + 2 + 22);
}

#[test]
fn opcode_bits_63_and_62_do_not_matter() {
    let bare = [scissor((0, 0, 1280, 960)), modes(ONE_CYCLE, 0)].concat();
    let bare = [bare, strip(0, 8, 0.0, 5.0)].concat();
    for prefix in [0x40, 0x80, 0xc0] {
        let mut words = bare.clone();
        for start in [0, 2, 4] {
            words[start] |= prefix << 24;
        }
        assert_eq!(walk(&[&words]), walk(&[&bare]));
    }
}

/// One stream that uses every state and command the walker reads.
fn mixed_stream() -> Vec<u32> {
    let mut words = Vec::new();
    words.extend(scissor((0, 0, 1280, 960)));
    words.extend(image(SET_COLOR_IMAGE, 2));
    words.extend(modes(FILL | 8, 0));
    words.extend(corners(FILL_RECTANGLE, (0, 0, 1276, 956)));
    words.extend(op(0x27));
    words.extend(image(SET_TEXTURE_IMAGE, 2));
    words.extend([LOAD_BLOCK << 24, 63 << 12 | 0x800]);
    words.extend(modes(TWO_CYCLE, Z_COMPARE | Z_UPDATE | IMAGE_READ));
    words.extend(strip(3, 29, 1.5, 30.25));
    words.extend(scissor((40, 8, 600, 24)));
    words.extend(strip(3, 29, 1.5, 30.25));
    words.extend(corners(TEXTURE_RECTANGLE, (0, 0, 80, 80)));
    words.extend([0, 0]);
    words.extend(op(0x29));
    words
}

#[test]
fn state_and_counts_carry_across_every_cut() {
    let words = mixed_stream();
    let whole = walk(&[&words]);
    assert_eq!(whole.unsized_commands, 0);
    assert!(whole.fill_clocks > 0 && whole.image_read_pixels > 0 && whole.load_bytes > 0);
    let mut cut_commands = 0;
    // The bus delivers eight bytes at a time, so a stream can stop anywhere.
    for cut in (0..=words.len()).step_by(2) {
        let mut walker = RdpWorkWalker::default();
        let (first, resume) = match walker.walk(&words[..cut]).unwrap() {
            RawRdpScan::Complete(work) => (work, cut),
            RawRdpScan::Incomplete {
                complete_prefix,
                command_start,
                bytes_required,
                bytes_available,
            } => {
                cut_commands += 1;
                assert_eq!(command_start + bytes_available as usize, cut * 4);
                assert!(bytes_required > bytes_available);
                (complete_prefix, command_start / 4)
            }
        };
        let rest = walker.walk(&words[resume..]).unwrap().complete().unwrap();
        assert_eq!(first.merge(rest), whole, "cut before word {cut}");
    }
    assert_eq!(cut_commands, 3 + 3 + 1);
}

#[test]
fn a_draw_or_load_without_its_state_is_reported_and_not_guessed() {
    let strip = strip(0, 8, 0.0, 10.0);
    let fill = corners(FILL_RECTANGLE, (0, 0, 40, 40));
    let limits = scissor((0, 0, 1280, 960));
    let unsized_work = |parts: &[&[u32]]| {
        let work = walk(parts);
        assert_eq!(
            (work.rows, work.load_bytes, work.atomic_primitives),
            (0, 0, 0)
        );
        work.unsized_commands
    };
    assert_eq!(unsized_work(&[&strip]), 1);
    assert_eq!(unsized_work(&[&limits, &strip]), 1);
    assert_eq!(unsized_work(&[&modes(ONE_CYCLE, 0), &strip]), 1);
    // Fill cycle needs the size of a target pixel. One cycle does not.
    assert_eq!(unsized_work(&[&limits, &modes(FILL | 8, 0), &fill]), 1);
    assert_eq!(
        walk(&[&limits, &modes(ONE_CYCLE, 0), &fill]).unsized_commands,
        0
    );
    assert_eq!(unsized_work(&[&[LOAD_BLOCK << 24, 3 << 12]]), 1);
}

#[test]
fn an_unknown_opcode_is_an_error() {
    let words = [op(0x27), op(0x11)].concat();
    let error = RdpWorkWalker::default()
        .walk(&words)
        .unwrap_err()
        .to_string();
    assert!(error.contains("0x11") && error.contains("0x8"), "{error}");
}

#[test]
fn the_shared_scanner_agrees_on_every_count_it_has() {
    let words = mixed_stream();
    let work = walk(&[&words]);
    let scan = crate::inspect_raw_rdp_structural_workload(&words)
        .unwrap()
        .complete()
        .unwrap();
    assert_eq!(work.command_words, scan.wire_bytes() as u64 / 8);
    assert_eq!(work.triangles, scan.triangles().total() as u64);
    assert_eq!(work.rectangles, scan.rectangles().total() as u64);
    let syncs = scan.sync_sites();
    assert_eq!(
        work.syncs,
        (syncs.load() + syncs.pipe() + syncs.tile()) as u64
    );
    assert_eq!(work.full_syncs, syncs.full() as u64);
}
