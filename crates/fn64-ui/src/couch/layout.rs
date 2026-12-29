//! Pure window partitioning for the in-game view, in physical pixels.

/// Integer pixel rectangle, directly usable as a wgpu viewport/scissor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl ViewportRect {
    pub const fn right(self) -> u32 {
        self.x + self.width
    }

    pub const fn bottom(self) -> u32 {
        self.y + self.height
    }
}

/// Reserve the same physical gutter for the game, dock and adjacent quick drawer.
/// The shell provides physical size only. Leave half the window for very small games.
pub fn compute_drawer_rect(window_size: (u32, u32)) -> ViewportRect {
    let width = (window_size.0 / 4).max(300).min(window_size.0 / 2);
    ViewportRect {
        x: window_size.0 - width,
        y: 0,
        width,
        height: window_size.1,
    }
}

/// The floating smoked-obsidian `F1` Quick Drawer, in physical pixels.
///
/// When the `Tab` docked drawer is closed, floats inset from the right edge so
/// the full-bleed game frame stays unobstructed on the left. When `Tab` docked
/// room chat is simultaneously open during an online match, floats immediately
/// to the left of the docked panel so both coexist without overlapping.
pub fn compute_floating_drawer_rect(
    window_size: (u32, u32),
    scale_factor: f32,
    docked_open: bool,
) -> ViewportRect {
    let (win_w, win_h) = window_size;
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let margin = (16.0 * scale).round() as u32;
    let right_limit = if docked_open {
        compute_drawer_rect(window_size).x.saturating_sub(margin)
    } else {
        win_w.saturating_sub(margin)
    };
    let desired_w = ((win_w as f32 * 0.25).clamp(340.0 * scale, 440.0 * scale)).round() as u32;
    let max_w = right_limit.saturating_sub(margin);
    let width = desired_w.min(max_w);
    let x = right_limit.saturating_sub(width);
    let y = margin.min(win_h / 2);
    let height = win_h.saturating_sub(y.saturating_mul(2));
    ViewportRect {
        x,
        y,
        width,
        height,
    }
}

/// Where the game frame goes: the largest 4:3 (or 16:9) rectangle centred in
/// the window, or in the space left of the drawer when it is open.
///
/// A 16:9 window at least 1200 pixels wide with the dock open and 4:3 selected fills exactly. Other
/// window shapes cannot keep the aspect ratio without bars.
pub fn compute_game_viewport_rect(
    window_size: (u32, u32),
    drawer_open: bool,
    aspect_4_3: bool,
) -> ViewportRect {
    let (window_width, window_height) = window_size;
    let area_width = if drawer_open {
        compute_drawer_rect(window_size).x
    } else {
        window_width
    };
    let (num, den): (u64, u64) = if aspect_4_3 { (4, 3) } else { (16, 9) };
    let (area_w, area_h) = (u64::from(area_width), u64::from(window_height));
    let (width, height) = if area_w * den > area_h * num {
        ((area_h * num / den) as u32, window_height)
    } else {
        (area_width, (area_w * den / num) as u32)
    };
    let spare = area_width - width;
    ViewportRect {
        // The odd pixel goes to the left so the frame stays flush with the drawer.
        x: spare - spare / 2,
        y: (window_height - height) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u32, y: u32, width: u32, height: u32) -> ViewportRect {
        ViewportRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn narrow_dock_reserves_space_without_overlapping_the_game_or_quick_drawer() {
        for width in [640, 900, 1024, 1199] {
            let window = (width, 720);
            let dock = compute_drawer_rect(window);
            assert_eq!(dock.width, 300);
            assert_eq!(dock.right(), width);
            assert!(compute_game_viewport_rect(window, true, true).right() <= dock.x);
            assert!(compute_floating_drawer_rect(window, 1.5, true).right() <= dock.x);
        }
    }

    #[test]
    fn open_drawer_on_16_9_fills_the_window_with_no_bars_or_overlap() {
        for window in [
            (1280, 720),
            (1600, 900),
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
        ] {
            let game = compute_game_viewport_rect(window, true, true);
            let drawer = compute_drawer_rect(window);
            assert_eq!(game, rect(0, 0, window.0 / 4 * 3, window.1));
            assert_eq!(game.right(), drawer.x);
            assert_eq!(drawer.width, window.0 / 4);
            assert_eq!(drawer.right(), window.0);
        }
    }

    #[test]
    fn floating_drawer_coexists_with_docked_drawer_without_overlap() {
        let docked = compute_drawer_rect((1920, 1080));
        let floating_alone = compute_floating_drawer_rect((1920, 1080), 1.0, false);
        assert!(floating_alone.right() <= 1920 - 16);
        assert!(floating_alone.width >= 340 && floating_alone.width <= 440);

        let floating_beside_dock = compute_floating_drawer_rect((1920, 1080), 1.0, true);
        assert!(
            floating_beside_dock.right() <= docked.x,
            "floating drawer {floating_beside_dock:?} must not overlap docked drawer {docked:?}"
        );
        assert!(floating_beside_dock.x >= 16);
    }

    #[test]
    fn closed_drawer_centres_the_game() {
        assert_eq!(
            compute_game_viewport_rect((1920, 1080), false, true),
            rect(240, 0, 1440, 1080)
        );
        assert_eq!(
            compute_game_viewport_rect((1920, 1080), false, false),
            rect(0, 0, 1920, 1080)
        );
    }

    #[test]
    fn other_shapes_keep_aspect_inside_the_game_area() {
        assert_eq!(
            compute_game_viewport_rect((1600, 1000), true, true),
            rect(0, 50, 1200, 900)
        );
        assert_eq!(
            compute_game_viewport_rect((1920, 1080), true, false),
            rect(0, 135, 1440, 810)
        );
        for window in [(0, 0), (1, 1), (333, 2000), (5120, 1440), (1366, 768)] {
            for open in [false, true] {
                for four_three in [false, true] {
                    let game = compute_game_viewport_rect(window, open, four_three);
                    let limit = if open {
                        compute_drawer_rect(window).x
                    } else {
                        window.0
                    };
                    assert!(game.right() <= limit && game.bottom() <= window.1);
                }
            }
        }
    }
}
