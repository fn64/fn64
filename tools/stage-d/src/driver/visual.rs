// `examples/compare_inputs` compiles `mod driver` without pixel extraction.
#![allow(dead_code)]

//! Pure-integer, deterministic spatial summary of a post-VI RGBA8 framebuffer.
//!
//! Computes an 8×6 interior tile grid (mean RGB + coarse 4-quadrant spatial
//! signature) plus top/bottom letterbox bars, bottom subtitle-band statistics,
//! and interior darkness in one fixed 80×60 strided pass (zero allocations,
//! zero floating-point arithmetic, resolution-independent across VI modes).

pub const TILE_COLS: usize = 8;
pub const TILE_ROWS: usize = 6;
pub const TILE_COUNT: usize = TILE_COLS * TILE_ROWS; // 48

/// Default per-tile L1 color jump (`mean channel Δ >= 24`) for scene-cut detection.
pub const SCENE_CUT_TILE_L1: u16 = 72;

/// Default per-tile L1 threshold (`mean channel Δ <= 2`) for static-tile matching.
pub const STATIC_TILE_MAX_L1: u16 = 6;

const SAMPLE_W: usize = 80;
const SAMPLE_H: usize = 60;
const INTERIOR_X_START: usize = 4;
const INTERIOR_X_END: usize = 76; // 72 interior columns (excludes 5% L/R VI overscan)
const INTERIOR_COLS: usize = INTERIOR_X_END - INTERIOR_X_START;
const TILE_Y_START: usize = 3;
const TILE_Y_END: usize = 57; // 54 interior rows = 6 × 9
const TILE_STEP: usize = 9;
const TILE_SAMPLES: u32 = (TILE_STEP * TILE_STEP) as u32; // 81
const MID_Y_START: usize = 10; // ~17% of H
const MID_Y_END: usize = 48; // 80% of H
const BOT_BAND_Y_START: usize = 48; // 80% of H
const BOT_BAND_Y_END: usize = 58; // ~97% of H
const DARK_BAR_MAX_CH: u8 = 18;
const BOT_BAND_DARK_MAX_CH: u8 = 20;
const BOT_BAND_BRIGHT_MIN_CH: u8 = 160;
/// >= 95% of 72 interior columns (`69 / 72 = 95.83%`).
const DARK_ROW_MIN_COLS: usize = 69;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    /// Coarse 8-bit 4-quadrant luma signature catching equal-mean highlight flips.
    pub sig: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameVisualSummary {
    /// 8×6 interior grid (excluding 5% left/right/top/bottom VI overscan margins).
    pub tiles: [TileRgb; TILE_COUNT],
    /// Contiguous top/bottom pure-dark rows (>=95% interior pixels with max(R,G,B) <= 18), in % of H (0..=100).
    pub top_black_pct: u8,
    pub bot_black_pct: u8,
    /// Bottom subtitle band (y in 80%..97% of H, interior x): % dark (<=20) and % bright (>=160).
    pub bot_band_dark_pct: u8,
    pub bot_band_bright_pct: u8,
    /// Interior scene (y in 17%..80% of H): % dark (<=18) — separates lit letterbox from black/starfield.
    pub mid_dark_pct: u8,
}

impl Default for FrameVisualSummary {
    fn default() -> Self {
        Self {
            tiles: [TileRgb::default(); TILE_COUNT],
            top_black_pct: 0,
            bot_black_pct: 0,
            bot_band_dark_pct: 0,
            bot_band_bright_pct: 0,
            mid_dark_pct: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangedYStats {
    pub count: u8,
    /// Mean tile row of changed tiles scaled by 10 (`0..=50`).
    pub centroid_y_x10: u8,
    pub min_row: u8,
    pub max_row: u8,
}

/// Extract a deterministic integer visual summary from an RGBA8 framebuffer.
/// Returns `None` if dimensions are empty or `rgba` is truncated.
pub fn extract(rgba: &[u8], width: usize, height: usize) -> Option<FrameVisualSummary> {
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    if width == 0 || height == 0 || rgba.len() < expected {
        return None;
    }

    let mut r_sum = [0u32; TILE_COUNT];
    let mut g_sum = [0u32; TILE_COUNT];
    let mut b_sum = [0u32; TILE_COUNT];
    let mut q_sum = [[0u32; 4]; TILE_COUNT];
    let mut row_dark = [false; SAMPLE_H];
    let mut mid_dark: u32 = 0;
    let mut bot_dark: u32 = 0;
    let mut bot_bright: u32 = 0;

    let mut xs = [0usize; INTERIOR_COLS];
    for (i, slot) in xs.iter_mut().enumerate() {
        *slot = ((INTERIOR_X_START + i) * width) / SAMPLE_W;
    }

    for (sy, is_dark_row) in row_dark.iter_mut().enumerate() {
        let y = (sy * height) / SAMPLE_H;
        let row_base = y * width;
        let in_tiles = (TILE_Y_START..TILE_Y_END).contains(&sy);
        let (ty, ly) = if in_tiles {
            let rel = sy - TILE_Y_START;
            (rel / TILE_STEP, rel % TILE_STEP)
        } else {
            (0, 0)
        };
        let q_row = usize::from(ly >= 4) * 2;
        let in_mid = (MID_Y_START..MID_Y_END).contains(&sy);
        let in_bot = (BOT_BAND_Y_START..BOT_BAND_Y_END).contains(&sy);
        let mut dark_cols = 0usize;

        for (ix, &x) in xs.iter().enumerate() {
            let p = (row_base + x) * 4;
            let r = rgba[p];
            let g = rgba[p + 1];
            let b = rgba[p + 2];
            let max_c = r.max(g).max(b);

            if max_c <= DARK_BAR_MAX_CH {
                dark_cols += 1;
                if in_mid {
                    mid_dark += 1;
                }
            }
            if in_bot {
                if max_c <= BOT_BAND_DARK_MAX_CH {
                    bot_dark += 1;
                }
                if max_c >= BOT_BAND_BRIGHT_MIN_CH {
                    bot_bright += 1;
                }
            }
            if in_tiles {
                let tx = ix / TILE_STEP;
                let lx = ix % TILE_STEP;
                let ti = ty * TILE_COLS + tx;
                r_sum[ti] += u32::from(r);
                g_sum[ti] += u32::from(g);
                b_sum[ti] += u32::from(b);
                let luma = (u32::from(r) + (u32::from(g) << 1) + u32::from(b)) >> 2;
                let qi = q_row + usize::from(lx >= 4);
                q_sum[ti][qi] += luma;
            }
        }
        *is_dark_row = dark_cols >= DARK_ROW_MIN_COLS;
    }

    let mut tiles = [TileRgb::default(); TILE_COUNT];
    for i in 0..TILE_COUNT {
        // Quadrant sample counts in a 9×9 tile split at index 4:
        // q0 = 4×4 (16), q1 = 4×5 (20), q2 = 5×4 (20), q3 = 5×5 (25).
        let q0 = ((q_sum[i][0] >> 4) >> 6) as u8;
        let q1 = ((q_sum[i][1] / 20) >> 6) as u8;
        let q2 = ((q_sum[i][2] / 20) >> 6) as u8;
        let q3 = ((q_sum[i][3] / 25) >> 6) as u8;
        tiles[i] = TileRgb {
            r: (r_sum[i] / TILE_SAMPLES) as u8,
            g: (g_sum[i] / TILE_SAMPLES) as u8,
            b: (b_sum[i] / TILE_SAMPLES) as u8,
            sig: q0 | (q1 << 2) | (q2 << 4) | (q3 << 6),
        };
    }

    let top_rows = row_dark.iter().take_while(|&&d| d).count();
    let bot_rows = row_dark.iter().rev().take_while(|&&d| d).count();
    let mid_total = ((MID_Y_END - MID_Y_START) * INTERIOR_COLS) as u32;
    let bot_total = ((BOT_BAND_Y_END - BOT_BAND_Y_START) * INTERIOR_COLS) as u32;

    Some(FrameVisualSummary {
        tiles,
        top_black_pct: ((top_rows * 100) / SAMPLE_H) as u8,
        bot_black_pct: ((bot_rows * 100) / SAMPLE_H) as u8,
        bot_band_dark_pct: ((bot_dark * 100) / bot_total) as u8,
        bot_band_bright_pct: ((bot_bright * 100) / bot_total) as u8,
        mid_dark_pct: ((mid_dark * 100) / mid_total) as u8,
    })
}

#[inline]
pub fn tile_l1(a: TileRgb, b: TileRgb) -> u16 {
    u16::from(a.r.abs_diff(b.r)) + u16::from(a.g.abs_diff(b.g)) + u16::from(a.b.abs_diff(b.b))
}

/// Count of tiles (`0..=48`) whose L1 color delta is at most `max_l1`.
pub fn static_tiles(a: &FrameVisualSummary, b: &FrameVisualSummary, max_l1: u16) -> u8 {
    let mut count = 0u8;
    for i in 0..TILE_COUNT {
        if tile_l1(a.tiles[i], b.tiles[i]) <= max_l1 {
            count += 1;
        }
    }
    count
}

/// Count of tiles (`0..=48`) whose L1 color delta is at least `min_l1`.
pub fn scene_cut_tiles(a: &FrameVisualSummary, b: &FrameVisualSummary, min_l1: u16) -> u8 {
    let mut count = 0u8;
    for i in 0..TILE_COUNT {
        if tile_l1(a.tiles[i], b.tiles[i]) >= min_l1 {
            count += 1;
        }
    }
    count
}

/// Count of bottom-row tiles (`ty == 5`, `0..=8`) within `max_l1`.
pub fn bottom_row_static_tiles(a: &FrameVisualSummary, b: &FrameVisualSummary, max_l1: u16) -> u8 {
    let start = (TILE_ROWS - 1) * TILE_COLS;
    let mut count = 0u8;
    for i in start..TILE_COUNT {
        if tile_l1(a.tiles[i], b.tiles[i]) <= max_l1 {
            count += 1;
        }
    }
    count
}

/// Changed-tile count and vertical centroid/span between two frames.
/// A tile counts as changed when `tile_l1 >= min_l1` or its 4-quadrant signature differs.
pub fn changed_y_stats(
    a: &FrameVisualSummary,
    b: &FrameVisualSummary,
    min_l1: u16,
) -> Option<ChangedYStats> {
    let mut count = 0u32;
    let mut row_sum = 0u32;
    let mut min_row = u8::MAX;
    let mut max_row = 0u8;
    for i in 0..TILE_COUNT {
        if tile_l1(a.tiles[i], b.tiles[i]) >= min_l1 || a.tiles[i].sig != b.tiles[i].sig {
            let row = (i / TILE_COLS) as u8;
            count += 1;
            row_sum += u32::from(row);
            min_row = min_row.min(row);
            max_row = max_row.max(row);
        }
    }
    if count == 0 {
        return None;
    }
    let centroid_y_x10 = ((row_sum * 10 + (count / 2)) / count) as u8;
    Some(ChangedYStats {
        count: count as u8,
        centroid_y_x10,
        min_row,
        max_row,
    })
}

/// Returns `(changed_count, mean_tile_row_x10)` (`0..=50`) of tiles that changed.
pub fn changed_y_centroid(
    a: &FrameVisualSummary,
    b: &FrameVisualSummary,
    min_l1: u16,
) -> Option<(u8, u8)> {
    changed_y_stats(a, b, min_l1).map(|s| (s.count, s.centroid_y_x10))
}

pub fn changed_tile_count(a: &FrameVisualSummary, b: &FrameVisualSummary, min_l1: u16) -> u8 {
    changed_y_stats(a, b, min_l1).map_or(0, |s| s.count)
}

/// Classic widescreen letterbox or top letterbox + dark bottom subtitle band
/// on a lit interior scene (rejecting black/starfield crawls).
pub fn is_letterbox_cutscene(v: &FrameVisualSummary) -> bool {
    v.mid_dark_pct < 75
        && ((v.top_black_pct >= 8 && v.bot_black_pct >= 8)
            || (v.top_black_pct >= 8 && v.bot_band_dark_pct >= 60 && v.bot_band_bright_pct >= 2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_rgba(w: usize, h: usize, pixel: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = pixel(x, y);
                let i = (y * w + x) * 4;
                buf[i] = r;
                buf[i + 1] = g;
                buf[i + 2] = b;
                buf[i + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn extract_detects_widescreen_letterbox_and_rejects_starfield() {
        let w = 320;
        let h = 240;
        let letterbox = make_rgba(w, h, |_, y| {
            if y < 40 || y >= 200 {
                [0, 0, 0]
            } else {
                [80, 120, 160]
            }
        });
        let s = extract(&letterbox, w, h).unwrap();
        assert_eq!(s.top_black_pct, 16);
        assert_eq!(s.bot_black_pct, 16);
        assert_eq!(s.mid_dark_pct, 0);
        assert!(is_letterbox_cutscene(&s));

        // Dark starfield with black top/bottom bars must not classify as lit letterbox.
        let starfield = make_rgba(w, h, |x, y| {
            if (x + y) % 53 == 0 {
                [240, 240, 200]
            } else {
                [4, 4, 8]
            }
        });
        let sf = extract(&starfield, w, h).unwrap();
        assert!(sf.mid_dark_pct >= 75, "mid_dark_pct={}", sf.mid_dark_pct);
        assert!(!is_letterbox_cutscene(&sf));
    }

    #[test]
    fn extract_detects_top_bar_plus_bottom_subtitle_band() {
        let w = 320;
        let h = 240;
        let sub = make_rgba(w, h, |x, y| {
            if y < 24 {
                [0, 0, 0]
            } else if y >= 192 {
                // Dark bottom band with bright subtitle glyphs.
                if (204..220).contains(&y) && (60..240).contains(&x) && (x % 4 < 2) {
                    [230, 230, 230]
                } else {
                    [5, 5, 5]
                }
            } else {
                [70, 90, 110]
            }
        });
        let s = extract(&sub, w, h).unwrap();
        assert_eq!(s.top_black_pct, 10);
        assert!(s.bot_band_dark_pct >= 60, "bot_dark={}", s.bot_band_dark_pct);
        assert!(s.bot_band_bright_pct >= 2, "bot_bright={}", s.bot_band_bright_pct);
        assert_eq!(s.mid_dark_pct, 0);
        assert!(is_letterbox_cutscene(&s));
    }

    #[test]
    fn static_tiles_scene_cut_and_y_centroid_tracking() {
        let w = 320;
        let h = 240;
        // Static backdrop with a highlight bar moving from tile row 1 to tile row 4.
        let menu_row = |highlight_y: std::ops::Range<usize>| {
            let buf = make_rgba(w, h, |x, y| {
                if highlight_y.contains(&y) && (120..200).contains(&x) {
                    [40, 220, 40]
                } else {
                    [30, 35, 50]
                }
            });
            extract(&buf, w, h).unwrap()
        };
        let r1 = menu_row(48..76);
        let r2 = menu_row(84..112);
        let r4 = menu_row(164..192);
        // 47/48 or >=44/48 tiles remain static while cursor moves.
        assert!(static_tiles(&r1, &r2, STATIC_TILE_MAX_L1) >= 40);
        let (cnt12, cy12) = changed_y_centroid(&r1, &r2, STATIC_TILE_MAX_L1).unwrap();
        let (cnt24, cy24) = changed_y_centroid(&r2, &r4, STATIC_TILE_MAX_L1).unwrap();
        assert!(cnt12 >= 2 && cnt24 >= 2);
        assert!(cy24 > cy12, "expected downward centroid shift: {cy12} -> {cy24}");

        // Full scene cut changes >= 32/48 tiles by L1 >= 72.
        let other_scene = extract(&make_rgba(w, h, |_, _| [180, 140, 60]), w, h).unwrap();
        assert_eq!(scene_cut_tiles(&r1, &other_scene, SCENE_CUT_TILE_L1), 48);
    }

    #[test]
    fn resolution_independence_and_equal_mean_sig_flip() {
        let a = extract(&make_rgba(320, 240, |_, y| if y < 120 { [200, 100, 50] } else { [40, 80, 180] }), 320, 240).unwrap();
        let b = extract(&make_rgba(640, 480, |_, y| if y < 240 { [200, 100, 50] } else { [40, 80, 180] }), 640, 480).unwrap();
        assert_eq!(a, b);

        // Equal tile mean RGB, flipped top vs bottom half inside tile (0,0).
        let top_white = extract(
            &make_rgba(80, 60, |x, y| {
                if (4..13).contains(&x) && (3..7).contains(&y) {
                    [240, 240, 240]
                } else {
                    [10, 10, 10]
                }
            }),
            80,
            60,
        )
        .unwrap();
        let bot_white = extract(
            &make_rgba(80, 60, |x, y| {
                if (4..13).contains(&x) && (7..11).contains(&y) {
                    [240, 240, 240]
                } else {
                    [10, 10, 10]
                }
            }),
            80,
            60,
        )
        .unwrap();
        assert_eq!(tile_l1(top_white.tiles[0], bot_white.tiles[0]), 0);
        assert_ne!(top_white.tiles[0].sig, bot_white.tiles[0].sig);
        assert_eq!(changed_tile_count(&top_white, &bot_white, STATIC_TILE_MAX_L1), 1);
    }
}
